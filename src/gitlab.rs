//! GitLab REST API (`{base_url}/api/v4/...`, `PRIVATE-TOKEN` auth): the open
//! merge requests Oli wrote, is assigned or reviews, and renaming them.
//!
//! `merge_requests` without a project is instance-wide; `scope=created_by_me`
//! and `scope=assigned_to_me` give authored and assigned ones,
//! `scope=all&reviewer_username=` the review requests. Writes go to
//! `projects/{id}/merge_requests/{iid}` (PUT) and need a token with the `api`
//! scope; `read_api` is enough for the listing.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::config::GitLabConfig;

pub struct GitLab {
    http: reqwest::Client,
    cfg: GitLabConfig,
}

#[derive(Debug, Clone)]
pub struct MergeRequest {
    pub id: u64,
    pub project_id: u64,
    pub iid: u64,
    /// `!123`
    pub reference: String,
    /// The project's path without the top-level group (everything is under
    /// it), e.g. `vitaal/backend`. Repo names repeat across groups, so the
    /// rest of the path stays.
    pub project: String,
    pub title: String,
    pub source_branch: String,
    pub draft: bool,
    /// GitLab's `detailed_merge_status`, e.g. `mergeable`, `ci_still_running`.
    pub merge_status: String,
    pub role: Role,
    pub updated_at: String,
    /// The MR's page in GitLab.
    pub web_url: String,
}

/// How an MR is Oli's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Author,
    Assignee,
    Reviewer,
}

impl MergeRequest {
    /// `vitaal/backend!42`, how Claude and Oli refer to it.
    pub fn handle(&self) -> String {
        format!("{}{}", self.project, self.reference)
    }

    /// Every word of `query` appears in the reference, title or branch (any case).
    pub fn matches(&self, query: &str) -> bool {
        let hay = format!("{} {} {}", self.handle(), self.title, self.source_branch).to_lowercase();
        query.to_lowercase().split_whitespace().all(|w| hay.contains(w))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "mr": self.handle(), "title": self.title, "branch": self.source_branch,
            "draft": self.draft, "merge_status": self.merge_status,
            "role": match self.role {
                Role::Author => "author",
                Role::Assignee => "assignee",
                Role::Reviewer => "reviewer",
            },
            "updated_at": self.updated_at.get(..10).unwrap_or(""),
        })
    }
}

/// An MR by `path!iid`, or a bare `!iid` / `iid` that only one has. The path
/// may include the top-level group, or leave off leading groups if what's left
/// is still unique.
pub fn find_mr<'a>(mrs: &'a [MergeRequest], want: &str) -> Result<&'a MergeRequest> {
    let w = want.trim().to_lowercase();
    let (path, iid) = w.rsplit_once('!').unwrap_or(("", &w));
    let iid: u64 = iid
        .parse()
        .with_context(|| format!("{want:?} isn't like vitaal/backend!42"))?;
    // Whole path segments only: `backend` matches `vitaal/backend`, `end` doesn't.
    let ends_with =
        |long: &str, short: &str| long == short || long.strip_suffix(short).is_some_and(|rest| rest.ends_with('/'));
    let hits: Vec<&MergeRequest> = mrs
        .iter()
        .filter(|m| {
            let p = m.project.to_lowercase();
            m.iid == iid && (path.is_empty() || ends_with(&p, path) || ends_with(path, &p))
        })
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!("none of Oli's open MRs is {want}"),
        many => bail!(
            "{want} is ambiguous: {}",
            many.iter().map(|m| m.handle()).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn mr_from(v: &Value, role: Role) -> MergeRequest {
    let full = s(&v["references"]["full"]);
    let path = full.split('!').next().unwrap_or("");
    let project = path.split_once('/').map_or(path, |(_, rest)| rest).to_string();
    let iid = v["iid"].as_u64().unwrap_or(0);
    MergeRequest {
        id: v["id"].as_u64().unwrap_or(0),
        project_id: v["project_id"].as_u64().unwrap_or(0),
        iid,
        reference: format!("!{iid}"),
        project,
        title: s(&v["title"]),
        source_branch: s(&v["source_branch"]),
        draft: v["draft"].as_bool().unwrap_or(false),
        merge_status: s(&v["detailed_merge_status"]),
        role,
        updated_at: s(&v["updated_at"]),
        web_url: s(&v["web_url"]),
    }
}

/// GitLab marks drafts by title prefix; keeps a draft a draft when the new
/// title doesn't say either way.
fn keep_draft(title: &str, draft: bool) -> String {
    let t = title.trim();
    let l = t.to_lowercase();
    if draft
        && !["draft:", "draft ", "[draft]", "(draft)"]
            .iter()
            .any(|p| l.starts_with(p))
    {
        format!("Draft: {t}")
    } else {
        t.to_string()
    }
}

impl GitLab {
    pub fn new(cfg: GitLabConfig) -> Self {
        Self {
            http: reqwest::Client::new(),
            cfg,
        }
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.request(reqwest::Method::GET, path, None).await
    }

    async fn request(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = format!("{}/api/v4/{path}", self.cfg.base_url);
        let mut req = self
            .http
            .request(method.clone(), &url)
            .header("PRIVATE-TOKEN", &self.cfg.token);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.with_context(|| format!("{method} gitlab {path}"))?;
        let status = resp.status();
        let text = resp.text().await?;
        if status == reqwest::StatusCode::FORBIDDEN && text.contains("insufficient_scope") {
            bail!("{method} gitlab {path}: the token needs the `api` scope for this (it has only read access)");
        }
        if !status.is_success() {
            bail!(
                "{method} gitlab {path}: HTTP {status}: {}",
                text.chars().take(300).collect::<String>()
            );
        }
        serde_json::from_str(&text).with_context(|| format!("parsing gitlab {path}"))
    }

    /// Renames an MR, keeping it a draft if it was one. Returns it as it is now.
    pub async fn rename(&self, mr: &MergeRequest, title: &str) -> Result<MergeRequest> {
        if title.trim().is_empty() {
            bail!("title can't be empty");
        }
        let path = format!("projects/{}/merge_requests/{}", mr.project_id, mr.iid);
        let body = json!({ "title": keep_draft(title, mr.draft) });
        let v = self.request(reqwest::Method::PUT, &path, Some(&body)).await?;
        Ok(mr_from(&v, mr.role))
    }

    /// Open MRs Oli authored, is assigned to or reviews, most recently
    /// updated first. One that's several of those is listed once, under the
    /// first that applies.
    pub async fn open_merge_requests(&self) -> Result<Vec<MergeRequest>> {
        let me = s(&self.get("user").await?["username"]);
        let base = "merge_requests?state=opened&per_page=50&order_by=updated_at";
        let paths = [
            format!("{base}&scope=created_by_me"),
            format!("{base}&scope=assigned_to_me"),
            format!("{base}&scope=all&reviewer_username={me}"),
        ];
        let (authored, assigned, reviewing) =
            tokio::try_join!(self.get(&paths[0]), self.get(&paths[1]), self.get(&paths[2]))?;
        let mut out: Vec<MergeRequest> = Vec::new();
        for (role, list) in [
            (Role::Author, authored),
            (Role::Assignee, assigned),
            (Role::Reviewer, reviewing),
        ] {
            for v in list.as_array().into_iter().flatten() {
                let mr = mr_from(v, role);
                if !out.iter().any(|o| o.id == mr.id) {
                    out.push(mr);
                }
            }
        }
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_merge_requests() {
        let mr = mr_from(
            &json!({
                "id": 9, "iid": 42, "title": "Port sync", "source_branch": "vit-342-sync",
                "draft": true, "detailed_merge_status": "draft_status",
                "updated_at": "2026-10-08T10:00:00Z",
                "references": { "full": "researchable/vitaal/backend!42" },
            }),
            Role::Author,
        );
        assert_eq!(mr.reference, "!42");
        assert_eq!(mr.project, "vitaal/backend");
        assert_eq!(mr.handle(), "vitaal/backend!42");
        assert!(mr.draft);
    }

    #[test]
    fn finds_mrs_by_reference() {
        let mr = |project: &str, iid| MergeRequest {
            id: iid,
            project_id: 1,
            iid,
            reference: format!("!{iid}"),
            project: project.into(),
            title: String::new(),
            source_branch: String::new(),
            draft: false,
            merge_status: String::new(),
            role: Role::Author,
            updated_at: String::new(),
            web_url: String::new(),
        };
        let mrs = [
            mr("vitaal/backend", 42),
            mr("vitaal/frontend", 42),
            mr("vitaal/frontend", 7),
            mr("subit/backend", 7),
        ];
        let project = |want| find_mr(&mrs, want).map(|m| m.project.as_str());
        assert_eq!(project("Vitaal/Backend!42").unwrap(), "vitaal/backend");
        assert_eq!(project("researchable/vitaal/frontend!42").unwrap(), "vitaal/frontend");
        assert_eq!(project("backend!42").unwrap(), "vitaal/backend");
        assert_eq!(project("subit/backend!7").unwrap(), "subit/backend");
        assert!(project("!7").unwrap_err().to_string().contains("ambiguous"));
        assert!(project("end!42").is_err(), "matches whole segments only");
        assert!(project("!8").is_err());
    }

    #[test]
    fn drafts_stay_drafts() {
        assert_eq!(keep_draft("Port sync", true), "Draft: Port sync");
        assert_eq!(keep_draft("Draft: Port sync", true), "Draft: Port sync");
        assert_eq!(keep_draft("Draft: Port sync", false), "Draft: Port sync");
        assert_eq!(keep_draft(" Port sync ", false), "Port sync");
    }
}
