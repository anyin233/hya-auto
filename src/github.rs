//! GitHub repository events, read through the user's authenticated `gh` CLI.

use serde_json::{Value, json};
use tokio::process::Command;

// The Events API serves at most 300 events, 100 per page.
const PER_PAGE: usize = 100;
const MAX_PAGES: usize = 3;

/// One repository event, as returned by `GET /repos/{repo}/events`.
#[derive(Debug)]
pub struct Event {
    pub id: u64,
    pub raw: Value,
}

/// Events with an id above `after`, oldest first.
pub async fn events_after(repo: &str, after: u64) -> Result<Vec<Event>, String> {
    let mut newer = Vec::new();
    for page in 1..=MAX_PAGES {
        let batch = fetch_page(repo, page).await?;
        let full = batch.len() == PER_PAGE;
        let mut reached = false;
        for raw in batch {
            let id = event_id(&raw)?;
            if id <= after {
                reached = true;
            } else {
                newer.push(Event { id, raw });
            }
        }
        if reached || !full {
            break;
        }
    }
    newer.sort_by_key(|e| e.id);
    Ok(newer)
}

/// The newest event id, or 0 when the repository has no recent events.
pub async fn newest_id(repo: &str) -> Result<u64, String> {
    fetch_page(repo, 1)
        .await?
        .iter()
        .map(event_id)
        .try_fold(0, |max, id| Ok(max.max(id?)))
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
