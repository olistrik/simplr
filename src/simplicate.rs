//! Simplicate REST API v2 client (`{base_url}/api/v2/...`), authenticated with
//! the `Authentication-Key` / `Authentication-Secret` header pair.
//!
//! Write semantics (as verified live by stalker against the same tenant):
//! - create: `POST hours/hours` with `start_date` ("YYYY-MM-DD HH:MM:SS") + `hours`.
//! - update: `PUT hours/hours/{id}` with only the changed fields.
//! - retargeting project/service/type is done as delete + create.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::Config;

pub struct Simplicate {
    http: reqwest::Client,
    cfg: Config,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Named {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HourType {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Hour {
    pub id: String,
    #[serde(default)]
    pub employee: Named,
    pub project: Named,
    pub projectservice: Named,
    #[serde(rename = "type")]
    pub hour_type: HourType,
    /// "YYYY-MM-DD HH:MM:SS"
    pub start_date: String,
    pub hours: f64,
    #[serde(default)]
    pub is_time_defined: bool,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub locked: bool,
    /// Approval state, e.g. "to_forward", "supervisor_approved" or
    /// "supervisor_rejected". `hours/submission` keeps calling a rejected day
    /// "submitted", so this is the only place a rejection shows up.
    #[serde(default)]
    pub status: String,
}

impl Hour {
    pub fn rejected(&self) -> bool {
        self.status.ends_with("_rejected")
    }

    pub fn approved(&self) -> bool {
        self.status == "approved" || self.status.ends_with("_approved")
    }

    pub fn start(&self) -> Option<NaiveDateTime> {
        NaiveDateTime::parse_from_str(&self.start_date, "%Y-%m-%d %H:%M:%S").ok()
    }

    pub fn date(&self) -> Option<NaiveDate> {
        NaiveDate::parse_from_str(self.start_date.get(..10)?, "%Y-%m-%d").ok()
    }

    pub fn minutes(&self) -> i64 {
        (self.hours * 60.0).round() as i64
    }
}

/// What a new registration needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewHour {
    pub project_id: String,
    pub projectservice_id: String,
    pub type_id: String,
    pub start: NaiveDateTime,
    pub minutes: i64,
    pub note: String,
    /// Books the hours against a planned assignment, so its spent counter
    /// moves. Only settable on create: Simplicate ignores it in a PUT.
    pub assignment_id: Option<String>,
}

/// A planned assignment (resource planner) Oli is on.
#[derive(Debug, Clone)]
pub struct Assignment {
    pub id: String,
    pub name: String,
    pub project_id: String,
    pub project: String,
    pub projectservice_id: String,
    pub service: String,
    pub type_id: String,
    pub hour_type: String,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub hours_planned: f64,
    pub hours_spent: f64,
    pub status: String,
}

impl Assignment {
    pub fn covers(&self, d: NaiveDate) -> bool {
        self.start <= d && d <= self.end
    }

    pub fn matches(&self, project_id: &str, projectservice_id: &str, type_id: &str) -> bool {
        self.project_id == project_id && self.projectservice_id == projectservice_id && self.type_id == type_id
    }
}

/// The assignment to book on for this target and date. Weekly assignments
/// share their boundary day (Mon..Mon), so the latest-starting one wins.
pub fn assignment_for<'a>(
    assignments: &'a [Assignment],
    project_id: &str,
    projectservice_id: &str,
    type_id: &str,
    date: NaiveDate,
) -> Option<&'a Assignment> {
    assignments
        .iter()
        .filter(|a| a.covers(date) && a.matches(project_id, projectservice_id, type_id))
        .max_by_key(|a| a.start)
}

/// Fields that can change in place. `None` means unchanged.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HourChanges {
    pub start: Option<NaiveDateTime>,
    pub minutes: Option<i64>,
    pub note: Option<String>,
}

fn hours_decimal(minutes: i64) -> f64 {
    minutes as f64 / 60.0
}

fn fmt_dt(dt: NaiveDateTime) -> String {
    dt.format("%Y-%m-%d %H:%M:%S").to_string()
}

impl Simplicate {
    pub fn new(cfg: Config) -> Self {
        Self {
            http: reqwest::Client::new(),
            cfg,
        }
    }

    pub fn employee_id(&self) -> &str {
        &self.cfg.employee_id
    }

    pub fn week_hours(&self) -> f64 {
        self.cfg.week_hours
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value> {
        let url = format!("{}/api/v2/{path}", self.cfg.base_url);
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header("Authentication-Key", &self.cfg.api_key)
            .header("Authentication-Secret", &self.cfg.api_secret)
            .query(query);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.with_context(|| format!("{method} {path}"))?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            bail!("{method} {path}: HTTP {status}: {text}");
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).with_context(|| format!("parsing {method} {path}"))
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.request(reqwest::Method::GET, path, query, None).await
    }

    /// Offset-walks a list endpoint until a page comes back short.
    async fn get_all(&self, path: &str, query: &[(&str, String)]) -> Result<Vec<Value>> {
        const PAGE: usize = 100;
        let mut out = Vec::new();
        for offset in (0..).step_by(PAGE) {
            let mut q = query.to_vec();
            q.push(("limit", PAGE.to_string()));
            q.push(("offset", offset.to_string()));
            let v = self.get(path, &q).await?;
            let page = v["data"].as_array().cloned().unwrap_or_default();
            let n = page.len();
            out.extend(page);
            if n < PAGE || offset >= 100 * PAGE {
                break;
            }
        }
        Ok(out)
    }

    /// Returns the employee's display name, mainly to check the key and id work together.
    pub async fn whoami(&self) -> Result<String> {
        let v = self.get(&format!("hrm/employee/{}", self.cfg.employee_id), &[]).await?;
        Ok(v["data"]["name"].as_str().unwrap_or("?").to_string())
    }

    /// Hours for `from..=to`, oldest first.
    pub async fn hours(&self, from: NaiveDate, to: NaiveDate) -> Result<Vec<Hour>> {
        let rows = self
            .get_all(
                "hours/hours",
                &[
                    ("q[employee.id]", self.cfg.employee_id.clone()),
                    ("q[start_date][ge]", format!("{from} 00:00:00")),
                    ("q[start_date][le]", format!("{to} 23:59:59")),
                    ("sort", "start_date".into()),
                ],
            )
            .await?;
        rows.into_iter()
            .map(|r| serde_json::from_value(r).context("parsing hour"))
            .collect()
    }

    /// The days in `from..=to` that have been submitted for approval.
    pub async fn submitted_days(&self, from: NaiveDate, to: NaiveDate) -> Result<Vec<NaiveDate>> {
        let v = self
            .get(
                "hours/submission",
                &[
                    ("q[start_date]", from.to_string()),
                    ("q[end_date]", to.to_string()),
                    ("q[employee_id]", self.cfg.employee_id.clone()),
                ],
            )
            .await?;
        // Each day is "submitted", "yet_to_turn_in" or "no_hours".
        Ok(v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["status"] == "submitted")
            .filter_map(|d| d["date"].as_str()?.parse().ok())
            .collect())
    }

    /// Submits all of our hours in `from..=to` for approval.
    pub async fn submit(&self, from: NaiveDate, to: NaiveDate) -> Result<()> {
        let body = json!({
            "employee_id": self.cfg.employee_id,
            "start_date": from.to_string(),
            "end_date": to.to_string(),
        });
        self.request(reqwest::Method::POST, "hours/submission", &[], Some(body))
            .await?;
        Ok(())
    }

    /// Fetches one entry and refuses if it isn't ours: the API key is org-wide,
    /// so this is the guard against touching a colleague's hours.
    async fn owned_hour(&self, id: &str) -> Result<Hour> {
        let v = self.get(&format!("hours/hours/{id}"), &[]).await?;
        let h: Hour = serde_json::from_value(v["data"].clone()).context("parsing hour")?;
        if h.employee.id != self.cfg.employee_id {
            bail!("{id} belongs to {}, not you; refusing", h.employee.name);
        }
        if h.locked {
            bail!("{id} is locked (already approved/invoiced)");
        }
        Ok(h)
    }

    pub async fn create_hour(&self, h: &NewHour) -> Result<String> {
        let mut body = json!({
            "employee_id": self.cfg.employee_id,
            "project_id": h.project_id,
            "projectservice_id": h.projectservice_id,
            "type_id": h.type_id,
            "start_date": fmt_dt(h.start),
            "hours": hours_decimal(h.minutes),
            "is_time_defined": true,
            "note": h.note,
        });
        if let Some(a) = &h.assignment_id {
            body["assignment_id"] = json!(a);
        }
        let v = self
            .request(reqwest::Method::POST, "hours/hours", &[], Some(body))
            .await?;
        Ok(v["data"]["id"].as_str().or(v["id"].as_str()).unwrap_or("").to_string())
    }

    pub async fn update_hour(&self, id: &str, c: &HourChanges) -> Result<()> {
        self.owned_hour(id).await?;
        let mut body = json!({});
        if let Some(s) = c.start {
            body["start_date"] = json!(fmt_dt(s));
        }
        if let Some(m) = c.minutes {
            body["hours"] = json!(hours_decimal(m));
        }
        if let Some(n) = &c.note {
            body["note"] = json!(n);
        }
        self.request(reqwest::Method::PUT, &format!("hours/hours/{id}"), &[], Some(body))
            .await?;
        Ok(())
    }

    pub async fn delete_hour(&self, id: &str) -> Result<()> {
        self.owned_hour(id).await?;
        self.request(reqwest::Method::DELETE, &format!("hours/hours/{id}"), &[], None)
            .await?;
        Ok(())
    }

    /// Projects whose name contains `term`. Returns compact JSON for Claude.
    pub async fn search_projects(&self, term: &str) -> Result<Value> {
        let rows = self
            .get(
                "projects/project",
                &[("q[name]", format!("*{term}*")), ("limit", "25".into())],
            )
            .await?;
        let out: Vec<Value> = rows["data"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                json!({
                    "id": p["id"],
                    "name": p["name"],
                    "project_number": p["project_number"],
                    "organization": p["organization"]["name"],
                    "status": p["project_status"]["label"],
                })
            })
            .collect();
        Ok(Value::Array(out))
    }

    /// A project's services with the hour types bookable on each.
    pub async fn project_services(&self, project_id: &str) -> Result<Value> {
        let rows = self
            .get_all("projects/service", &[("q[project_id]", project_id.to_string())])
            .await?;
        let out: Vec<Value> = rows
            .iter()
            .map(|s| {
                let types: Vec<Value> = s["hour_types"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| json!({ "type_id": t["hourstype"]["id"], "label": t["hourstype"]["label"] }))
                    .collect();
                json!({ "projectservice_id": s["id"], "name": s["name"], "status": s["status"], "hour_types": types })
            })
            .collect();
        Ok(Value::Array(out))
    }

    /// Every assignment Oli is on. There are few, so filtering by date happens client-side.
    pub async fn my_assignments(&self) -> Result<Vec<Assignment>> {
        let rows = self
            .get_all(
                "projects/assignment",
                &[("q[employees.id]", self.cfg.employee_id.clone())],
            )
            .await?;
        let date = |v: &Value| {
            v.as_str()
                .and_then(|s| NaiveDate::parse_from_str(s.get(..10)?, "%Y-%m-%d").ok())
        };
        let s = |v: &Value| v.as_str().unwrap_or("").to_string();
        Ok(rows
            .iter()
            .filter_map(|a| {
                Some(Assignment {
                    id: s(&a["id"]),
                    name: s(&a["name"]),
                    project_id: s(&a["project"]["id"]),
                    project: s(&a["project"]["name"]),
                    projectservice_id: s(&a["projectservice"]["id"]),
                    service: s(&a["projectservice"]["name"]),
                    type_id: s(&a["projecthourstype"]["hourstype"]["id"]),
                    hour_type: s(&a["projecthourstype"]["hourstype"]["label"]),
                    start: date(&a["start_date"])?,
                    end: date(&a["end_date"])?,
                    hours_planned: a["hours_total"].as_f64().unwrap_or(0.0),
                    hours_spent: a["spent_amount"].as_f64().unwrap_or(0.0),
                    status: s(&a["status"]["name"]),
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weekly(id: &str, start: &str, end: &str) -> Assignment {
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        Assignment {
            id: id.into(),
            name: String::new(),
            project_id: "p".into(),
            project: String::new(),
            projectservice_id: "s".into(),
            service: String::new(),
            type_id: "t".into(),
            hour_type: String::new(),
            start: d(start),
            end: d(end),
            hours_planned: 28.0,
            hours_spent: 0.0,
            status: String::new(),
        }
    }

    #[test]
    fn boundary_monday_goes_to_the_new_week() {
        let a = [
            weekly("old", "2026-10-05", "2026-10-12"),
            weekly("new", "2026-10-12", "2026-10-19"),
        ];
        let on = |d: &str| {
            assignment_for(&a, "p", "s", "t", NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap()).map(|a| a.id.as_str())
        };
        assert_eq!(on("2026-10-08"), Some("old"));
        assert_eq!(on("2026-10-12"), Some("new"));
        assert_eq!(on("2026-10-20"), None);
        assert!(assignment_for(&a, "p", "other", "t", NaiveDate::from_ymd_opt(2026, 10, 8).unwrap()).is_none());
    }
}
