//! Plane tickets kept on disk (`~/.cache/simplr/plane.redb`) and synced
//! incrementally: the listing is ordered by `-updated_at`, so a sync reads
//! pages until it passes the newest `updated_at` the last sync saw (the
//! watermark), usually one request instead of the several a full load takes.
//!
//! Deleted or archived tickets never show up as changes, so every
//! `FULL_SYNC_AFTER` the cache is thrown away and loaded from scratch.
//!
//! Tables: `tickets` (Plane id -> JSON `Ticket`), `projects` (id -> JSON
//! `Project`) and `meta` (`version`, `scope`, `me`, `watermark`, `full_sync`).
//! A sync writes only the tickets that changed, in one transaction.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::collections::HashMap;
use std::sync::Arc;

use crate::plane::{self, Plane, Project, Ticket};

const TICKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("tickets");
const PROJECTS: TableDefinition<&str, &[u8]> = TableDefinition::new("projects");
const META: TableDefinition<&str, &str> = TableDefinition::new("meta");

/// Bump when what's stored changes shape; older caches are then dropped.
const VERSION: &str = "2";

/// How many pages of 100 recently updated tickets a full load keeps.
const FULL_PAGES: u32 = 5;
/// Incremental syncs page in small steps: usually only a few tickets changed,
/// and Plane answers a page of 20 two to four times faster than one of 100.
const SYNC_PAGE_SIZE: u32 = 20;
/// An incremental sync that hasn't reached the watermark after this many
/// pages gives up and does a full load instead (about as many requests).
const SYNC_PAGES: u32 = 6;
const FULL_SYNC_AFTER: Duration = Duration::days(7);
/// The stored watermark trails the newest `updated_at` actually seen by this
/// much, so every sync re-scans a short trailing window. Plane's listing is
/// paged by offset over a list that keeps reordering under heavy churn, which
/// can silently skip a ticket caught mid-shift between two page fetches; this
/// doesn't make that airtight (Plane has no server-side time filter to do
/// that), but it narrows the window in which a ticket can be missed for good.
const SYNC_OVERLAP: Duration = Duration::minutes(5);

/// What simplr keeps from Plane: who Oli is there, project keys, tickets.
pub struct PlaneData {
    pub me: String,
    pub projects: Arc<HashMap<String, Project>>,
    /// Most recently updated first.
    pub tickets: Vec<Ticket>,
    /// The newest `updated_at` seen in the listing; the next sync starts here.
    pub watermark: Option<String>,
    pub full_sync: DateTime<Utc>,
}

impl PlaneData {
    /// Replaces tickets by id, adds new ones, and keeps the newest first.
    pub fn merge(&mut self, tickets: Vec<Ticket>) {
        for t in tickets {
            match self.tickets.iter_mut().find(|o| o.id == t.id) {
                Some(o) => *o = t,
                None => self.tickets.push(t),
            }
        }
        sort(&mut self.tickets);
    }

    pub fn needs_full_sync(&self) -> bool {
        Utc::now() - self.full_sync > FULL_SYNC_AFTER
    }
}

/// What an incremental sync found.
pub struct Changes {
    /// Set when a changed ticket was in a project simplr didn't know yet.
    pub projects: Option<Arc<HashMap<String, Project>>>,
    pub tickets: Vec<Ticket>,
    pub watermark: Option<String>,
}

pub enum Synced {
    Full(PlaneData),
    Changes(Changes),
}

fn sort(tickets: &mut [Ticket]) {
    tickets.sort_by_cached_key(|t| std::cmp::Reverse(plane::timestamp(&t.updated_at)));
}

/// `updated_at`, trailing by `SYNC_OVERLAP` so the next sync re-scans a short
/// window instead of resuming exactly where this one left off.
fn overlapped(updated_at: &str) -> Option<String> {
    plane::timestamp(updated_at).map(|t| (t - SYNC_OVERLAP).to_rfc3339())
}

/// The later of two RFC 3339 timestamps (as Plane writes them).
fn later(a: Option<String>, b: Option<&str>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) if plane::timestamp(b) > plane::timestamp(&a) => Some(b.to_string()),
        (None, Some(b)) => Some(b.to_string()),
        (a, _) => a,
    }
}

/// Loads everything again: who Oli is, projects, the `FULL_PAGES * 100` most
/// recently updated tickets.
pub async fn full(plane: &Plane) -> Result<PlaneData> {
    let (me, projects) = tokio::try_join!(plane.me(), plane.projects())?;
    let (rows, _) = plane.changed_tickets(None, 100, FULL_PAGES).await?;
    let tickets: Vec<Ticket> = rows.iter().map(|r| plane::ticket_from(r, &projects)).collect();
    Ok(PlaneData {
        me,
        projects: Arc::new(projects),
        watermark: tickets.first().and_then(|t| overlapped(&t.updated_at)),
        tickets,
        full_sync: Utc::now(),
    })
}

/// Tickets changed since `watermark`; a full load when there have been too
/// many changes to page through (or no watermark to start from).
pub async fn sync(plane: &Plane, watermark: Option<&str>, projects: &Arc<HashMap<String, Project>>) -> Result<Synced> {
    let Some(since) = watermark else {
        return Ok(Synced::Full(full(plane).await?));
    };
    let (rows, complete) = plane.changed_tickets(Some(since), SYNC_PAGE_SIZE, SYNC_PAGES).await?;
    if !complete {
        return Ok(Synced::Full(full(plane).await?));
    }
    let unknown = rows.iter().any(|r| !projects.contains_key(plane::project_id(r)));
    let new_projects = if unknown {
        Some(Arc::new(plane.projects().await?))
    } else {
        None
    };
    let known = new_projects.as_ref().unwrap_or(projects);
    let tickets: Vec<Ticket> = rows.iter().map(|r| plane::ticket_from(r, known)).collect();
    let overlap_watermark = tickets.first().and_then(|t| overlapped(&t.updated_at));
    Ok(Synced::Changes(Changes {
        projects: new_projects,
        watermark: later(Some(since.to_string()), overlap_watermark.as_deref()),
        tickets,
    }))
}

pub struct PlaneCache {
    db: Database,
}

impl PlaneCache {
    /// Opens (or creates) the cache, dropping its contents if they were
    /// written by another version or for another Plane workspace / key.
    /// Fails if another simplr already has it open.
    pub fn open(scope: &str) -> Result<Self> {
        let dir = dirs::cache_dir().context("no cache dir")?.join("simplr");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("plane.redb");
        let db = Database::create(&path).with_context(|| format!("opening {}", path.display()))?;
        let cache = Self { db };
        let txn = cache.db.begin_write()?;
        {
            let meta = txn.open_table(META)?;
            let current = |k: &str, want: &str| -> Result<bool> { Ok(meta.get(k)?.is_some_and(|v| v.value() == want)) };
            if !(current("version", VERSION)? && current("scope", scope)?) {
                drop(meta);
                txn.delete_table(TICKETS)?;
                txn.delete_table(PROJECTS)?;
                txn.delete_table(META)?;
                let mut meta = txn.open_table(META)?;
                meta.insert("version", VERSION)?;
                meta.insert("scope", scope)?;
            }
        }
        txn.commit()?;
        Ok(cache)
    }

    /// What's on disk, if a full load has ever been stored.
    pub fn load(&self) -> Result<Option<PlaneData>> {
        let txn = self.db.begin_read()?;
        let meta = txn.open_table(META)?;
        let get = |k: &str| -> Result<Option<String>> { Ok(meta.get(k)?.map(|v| v.value().to_string())) };
        let (Some(me), Some(full_sync)) = (get("me")?, get("full_sync")?) else {
            return Ok(None);
        };
        let full_sync = DateTime::parse_from_rfc3339(&full_sync)?.with_timezone(&Utc);
        let mut projects = HashMap::new();
        for row in txn.open_table(PROJECTS)?.iter()? {
            let (k, v) = row?;
            projects.insert(k.value().to_string(), serde_json::from_slice(v.value())?);
        }
        let mut tickets = Vec::new();
        for row in txn.open_table(TICKETS)?.iter()? {
            tickets.push(serde_json::from_slice(row?.1.value())?);
        }
        sort(&mut tickets);
        Ok(Some(PlaneData {
            me,
            projects: Arc::new(projects),
            tickets,
            watermark: get("watermark")?,
            full_sync,
        }))
    }

    /// Replaces everything with a full load.
    pub fn store_full(&self, d: &PlaneData) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.delete_table(TICKETS)?;
        txn.delete_table(PROJECTS)?;
        {
            let mut meta = txn.open_table(META)?;
            meta.insert("me", d.me.as_str())?;
            meta.insert("full_sync", d.full_sync.to_rfc3339().as_str())?;
            meta.remove("watermark")?;
            if let Some(w) = &d.watermark {
                meta.insert("watermark", w.as_str())?;
            }
            let mut projects = txn.open_table(PROJECTS)?;
            for (id, p) in d.projects.iter() {
                projects.insert(id.as_str(), serde_json::to_vec(p)?.as_slice())?;
            }
            write_tickets(&txn, &d.tickets)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Writes what an incremental sync found.
    pub fn store_changes(&self, c: &Changes) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            if let Some(w) = &c.watermark {
                txn.open_table(META)?.insert("watermark", w.as_str())?;
            }
            if let Some(ps) = &c.projects {
                txn.delete_table(PROJECTS)?;
                let mut projects = txn.open_table(PROJECTS)?;
                for (id, p) in ps.iter() {
                    projects.insert(id.as_str(), serde_json::to_vec(p)?.as_slice())?;
                }
            }
            write_tickets(&txn, &c.tickets)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Adds tickets fetched one by one; the watermark stays where it is, as
    /// these say nothing about what else changed.
    pub fn store_tickets(&self, tickets: &[Ticket]) -> Result<()> {
        if tickets.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        write_tickets(&txn, tickets)?;
        txn.commit()?;
        Ok(())
    }
}

fn write_tickets(txn: &redb::WriteTransaction, tickets: &[Ticket]) -> Result<()> {
    let mut table = txn.open_table(TICKETS)?;
    for t in tickets {
        table.insert(t.id.as_str(), serde_json::to_vec(t)?.as_slice())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(id: &str, at: &str) -> Ticket {
        Ticket {
            id: id.into(),
            key: format!("VIT-{id}"),
            title: String::new(),
            state: String::new(),
            state_group: "started".into(),
            project: String::new(),
            cycle_id: String::new(),
            assignees: vec![],
            priority: String::new(),
            updated_at: at.into(),
        }
    }

    #[test]
    fn merge_replaces_by_id_and_keeps_newest_first() {
        let mut d = PlaneData {
            me: String::new(),
            projects: Default::default(),
            tickets: vec![ticket("1", "2026-10-02T00:00:00Z"), ticket("2", "2026-10-01T00:00:00Z")],
            watermark: None,
            full_sync: Utc::now(),
        };
        d.merge(vec![
            ticket("2", "2026-10-03T00:00:00.5+00:00"),
            ticket("3", "2026-09-01T00:00:00Z"),
        ]);
        let ids: Vec<_> = d.tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["2", "1", "3"]);
    }

    #[test]
    fn watermark_only_moves_forward() {
        let w = Some("2026-10-02T00:00:00Z".to_string());
        assert_eq!(later(w.clone(), Some("2026-10-01T00:00:00Z")), w);
        assert_eq!(
            later(w, Some("2026-10-02T00:00:01+00:00")).as_deref(),
            Some("2026-10-02T00:00:01+00:00")
        );
        assert_eq!(later(None, None), None);
    }

    #[test]
    fn overlap_trails_the_newest_seen_timestamp() {
        let w = overlapped("2026-10-02T00:10:00Z").unwrap();
        let t = plane::timestamp(&w).unwrap();
        assert_eq!(t, plane::timestamp("2026-10-02T00:05:00Z").unwrap());
    }
}
