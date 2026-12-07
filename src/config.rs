//! User configuration: `~/.config/hya/bundles/anyin233/auto.toml`, delivered by the host as JSON.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

const DEFAULT_POLL_SECS: u64 = 60;
// GitHub asks Events API clients not to poll faster than `X-Poll-Interval` (60 s).
const MIN_POLL_SECS: u64 = 60;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    poll_interval_secs: Option<u64>,
    #[serde(default)]
    triggers: Vec<RawTrigger>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTrigger {
    id: String,
    source: String,
    workdir: PathBuf,
    model: Option<String>,
    prompt: Option<String>,
    // source = "github"
    repo: Option<String>,
    events: Option<Vec<String>>,
    #[serde(default)]
    ignore_actors: Vec<String>,
    // source = "webhook"
    token: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub poll_interval_secs: u64,
    pub triggers: Vec<Trigger>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    pub id: String,
    pub workdir: PathBuf,
    /// `provider/model`; the host's default model when absent.
    pub model: Option<(String, String)>,
    pub prompt: String,
    pub source: Source,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Github {
        repo: String,
        events: Vec<String>,
        ignore_actors: Vec<String>,
    },
    Webhook {
        token: Option<String>,
    },
}

pub const DEFAULT_GITHUB_PROMPT: &str = include_str!("../bundle/prompts/github-triage.md");

impl Config {
    /// Parse the host's JSON view of the bundle config. `null` means no config file.
    pub fn parse(value: Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self {
                poll_interval_secs: DEFAULT_POLL_SECS,
                triggers: Vec::new(),
            });
        }
        let raw: RawConfig = serde_json::from_value(value).map_err(|e| e.to_string())?;
        let poll_interval_secs = raw.poll_interval_secs.unwrap_or(DEFAULT_POLL_SECS);
        if poll_interval_secs < MIN_POLL_SECS {
            return Err(format!(
                "poll_interval_secs must be at least {MIN_POLL_SECS}"
            ));
        }
        let mut ids = HashSet::new();
        let mut triggers = Vec::new();
        for t in raw.triggers {
            if !ids.insert(t.id.clone()) {
                return Err(format!("duplicate trigger id `{}`", t.id));
            }
            triggers.push(trigger(t)?);
        }
        Ok(Self {
            poll_interval_secs,
            triggers,
        })
    }

    pub fn trigger(&self, id: &str) -> Option<&Trigger> {
        self.triggers.iter().find(|t| t.id == id)
    }
}

fn trigger(t: RawTrigger) -> Result<Trigger, String> {
    let id = t.id;
    let bad = |msg: &str| Err(format!("trigger `{id}`: {msg}"));
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return bad("id must be non-empty and use only [A-Za-z0-9_-]");
    }
    if !t.workdir.is_absolute() {
        return bad("workdir must be an absolute path");
    }
    let model = match t.model {
        None => None,
        Some(m) => match m.split_once('/') {
            Some((p, m)) if !p.is_empty() && !m.is_empty() => Some((p.to_owned(), m.to_owned())),
            _ => return bad("model must be `provider/model`"),
        },
    };
    let (source, prompt) = match t.source.as_str() {
        "github" => {
            if t.token.is_some() {
                return bad("`token` applies only to webhook triggers");
            }
            let Some(repo) = t.repo.filter(|r| is_repo(r)) else {
                return bad("github triggers need `repo = \"owner/name\"`");
            };
            let events = t.events.unwrap_or_else(|| vec!["issues.opened".into()]);
            if events.is_empty() {
                return bad("`events` must not be empty");
            }
            if let Some(e) = events.iter().find(|e| !is_event(e)) {
                return bad(&format!(
                    "unsupported event `{e}` (use issues.<action> or issue_comment.<action>)"
                ));
            }
            let prompt = t.prompt.unwrap_or_else(|| DEFAULT_GITHUB_PROMPT.to_owned());
            (
                Source::Github {
                    repo,
                    events,
                    ignore_actors: t.ignore_actors,
                },
                prompt,
            )
        }
        "webhook" => {
            if t.repo.is_some() || t.events.is_some() || !t.ignore_actors.is_empty() {
                return bad("`repo`, `events` and `ignore_actors` apply only to github triggers");
            }
            let Some(prompt) = t.prompt else {
                return bad("webhook triggers need a `prompt`");
            };
            (Source::Webhook { token: t.token }, prompt)
        }
        other => return bad(&format!("unknown source `{other}` (github or webhook)")),
    };
    Ok(Trigger {
        id,
        workdir: t.workdir,
        model,
        prompt,
        source,
    })
}

fn is_repo(repo: &str) -> bool {
    let seg = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    matches!(repo.split_once('/'), Some((o, n)) if seg(o) && seg(n))
}

fn is_event(event: &str) -> bool {
    matches!(event.split_once('.'), Some(("issues" | "issue_comment", action))
        if !action.is_empty() && action.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn github_trigger_defaults() {
        let cfg = Config::parse(json!({
            "triggers": [{ "id": "t", "source": "github", "repo": "o/r", "workdir": "/w" }]
        }))
        .unwrap();
        assert_eq!(cfg.poll_interval_secs, 60);
        let t = &cfg.triggers[0];
        assert_eq!(t.prompt, DEFAULT_GITHUB_PROMPT);
        assert_eq!(
            t.source,
            Source::Github {
                repo: "o/r".into(),
                events: vec!["issues.opened".into()],
                ignore_actors: vec![]
            }
        );
    }

    #[test]
    fn rejects_invalid_triggers() {
        for (trigger, needle) in [
            (
                json!({"id": "t", "source": "github", "workdir": "/w"}),
                "repo",
            ),
            (
                json!({"id": "t", "source": "github", "repo": "o/r", "workdir": "w"}),
                "absolute",
            ),
            (
                json!({"id": "t", "source": "github", "repo": "o/r", "workdir": "/w", "events": ["push"]}),
                "unsupported event",
            ),
            (
                json!({"id": "t", "source": "webhook", "workdir": "/w"}),
                "prompt",
            ),
            (
                json!({"id": "t", "source": "webhook", "workdir": "/w", "prompt": "p", "repo": "o/r"}),
                "only to github",
            ),
            (
                json!({"id": "t", "source": "github", "repo": "o/r", "workdir": "/w", "model": "gpt"}),
                "provider/model",
            ),
            (
                json!({"id": "a b", "source": "webhook", "workdir": "/w", "prompt": "p"}),
                "id must",
            ),
            (
                json!({"id": "t", "source": "cron", "workdir": "/w"}),
                "unknown source",
            ),
            (
                json!({"id": "t", "source": "github", "repo": "o/r", "workdir": "/w", "typo": 1}),
                "unknown field",
            ),
        ] {
            let err = Config::parse(json!({ "triggers": [trigger] })).unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
        let dup = json!({"id": "t", "source": "webhook", "workdir": "/w", "prompt": "p"});
        let err = Config::parse(json!({ "triggers": [dup.clone(), dup] })).unwrap_err();
        assert!(err.contains("duplicate"));
        assert!(Config::parse(json!({ "poll_interval_secs": 5 })).is_err());
    }

    #[test]
    fn null_config_has_no_triggers() {
        assert!(Config::parse(Value::Null).unwrap().triggers.is_empty());
    }
}
