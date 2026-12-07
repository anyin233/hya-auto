//! GitHub repository events, read through the user's authenticated `gh` CLI.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use tokio::process::Command;

// The Events API serves at most 300 events, 100 per page.
const PER_PAGE: usize = 100;
const MAX_PAGES: usize = 3;

/// One issue or issue-comment event, as returned by `GET /repos/{repo}/events`.
#[derive(Debug)]
pub struct Event {
    pub id: u64,
    pub raw: Value,
}

/// The issue events in the repository's event window, oldest first.
pub struct Window {
    pub events: Vec<Event>,
    /// False when the window was full, so events older than it may have been missed.
    pub complete: bool,
}

/// Read the whole event window. Event ids are unique but not ordered by publication: GitHub
/// publishes some event types (pushes) days late with ids from another range, so callers
/// track the ids they have seen instead of a high-water mark.
pub async fn issue_events(repo: &str) -> Result<Window, String> {
    let mut pages = Vec::new();
    for page in 1..=MAX_PAGES {
        let batch = fetch_page(repo, page).await?;
        let full = batch.len() == PER_PAGE;
        pages.push(batch);
        if !full {
            break;
        }
    }
    window(pages)
}

fn window(pages: Vec<Vec<Value>>) -> Result<Window, String> {
    let complete = pages.last().is_none_or(|p| p.len() < PER_PAGE);
    let mut events = Vec::new();
    for raw in pages.into_iter().flatten() {
        if matches!(
            raw["type"].as_str(),
            Some("IssuesEvent" | "IssueCommentEvent")
        ) {
            events.push(Event {
                id: event_id(&raw)?,
                raw,
            });
        }
    }
    // Offset pages over a live list can repeat events.
    events.sort_by(|a, b| {
        (a.raw["created_at"].as_str(), a.id).cmp(&(b.raw["created_at"].as_str(), b.id))
    });
    let mut ids = BTreeSet::new();
    events.retain(|e| ids.insert(e.id));
    Ok(Window { events, complete })
}

async fn fetch_page(repo: &str, page: usize) -> Result<Vec<Value>, String> {
    let path = format!("repos/{repo}/events?per_page={PER_PAGE}&page={page}");
    let out = Command::new("gh")
        .args(["api", "-H", "Accept: application/vnd.github+json", &path])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("cannot run `gh` (is the GitHub CLI installed and on PATH?): {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`gh api {path}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("`gh api {path}`: {e}"))
}

fn event_id(raw: &Value) -> Result<u64, String> {
    raw["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| format!("GitHub event without a numeric id: {}", raw["id"]))
}

/// Template context for an event that matches a trigger, or `None` to skip it.
pub fn matching_context(
    trigger: &str,
    repo: &str,
    events: &[String],
    ignore_actors: &[String],
    event: &Event,
) -> Option<Value> {
    let raw = &event.raw;
    let kind = match raw["type"].as_str()? {
        "IssuesEvent" => "issues",
        "IssueCommentEvent" => "issue_comment",
        _ => return None,
    };
    let payload = &raw["payload"];
    let name = format!("{kind}.{}", payload["action"].as_str()?);
    let actor = raw["actor"]["login"].as_str().unwrap_or_default();
    let issue = &payload["issue"];
    // Pull requests share the issues API; these triggers watch issues only.
    if !events.contains(&name)
        || ignore_actors.iter().any(|a| a.eq_ignore_ascii_case(actor))
        || !issue["pull_request"].is_null()
    {
        return None;
    }
    Some(json!({
        "trigger": trigger,
        "event": name,
        "repo": repo,
        "actor": actor,
        "issue": issue,
        "comment": payload["comment"],
        "payload": payload,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, action: &str, actor: &str, pr: bool) -> Event {
        let mut issue = json!({ "number": 7, "title": "Crash on start" });
        if pr {
            issue["pull_request"] = json!({ "url": "x" });
        }
        Event {
            id: 1,
            raw: json!({
                "id": "1", "type": kind, "actor": { "login": actor },
                "payload": { "action": action, "issue": issue, "comment": { "body": "hi" } }
            }),
        }
    }

    #[test]
    fn window_keeps_issue_events_once_in_time_order() {
        let ev =
            |id: &str, kind: &str, at: &str| json!({ "id": id, "type": kind, "created_at": at });
        // Pushes carry ids from another range and arrive late; page 2 repeats an event.
        let pages = vec![
            vec![
                ev("22000000003", "IssueCommentEvent", "2026-12-07T10:02:00Z"),
                ev("29000000000", "PushEvent", "2026-12-05T00:00:00Z"),
                ev("22000000002", "IssuesEvent", "2026-12-07T10:01:00Z"),
            ],
            vec![ev("22000000002", "IssuesEvent", "2026-12-07T10:01:00Z")],
        ];
        let w = window(pages).unwrap();
        assert!(w.complete);
        let ids: Vec<_> = w.events.iter().map(|e| e.id).collect();
        assert_eq!(ids, [22000000002, 22000000003]);
    }

    #[test]
    fn matches_only_configured_issue_events() {
        let events = vec![
            "issues.opened".to_owned(),
            "issue_comment.created".to_owned(),
        ];
        let ignore = vec!["Bot".to_owned()];
        let hit = |e: &Event| matching_context("t", "o/r", &events, &ignore, e);

        let ctx = hit(&event("IssuesEvent", "opened", "alice", false)).unwrap();
        assert_eq!(ctx["event"], "issues.opened");
        assert_eq!(ctx["issue"]["number"], 7);
        assert_eq!(ctx["actor"], "alice");
        assert!(hit(&event("IssueCommentEvent", "created", "alice", false)).is_some());

        assert!(hit(&event("IssuesEvent", "closed", "alice", false)).is_none());
        assert!(hit(&event("IssuesEvent", "opened", "bot", false)).is_none());
        assert!(hit(&event("IssueCommentEvent", "created", "alice", true)).is_none());
        assert!(hit(&event("PushEvent", "opened", "alice", false)).is_none());
    }
}
