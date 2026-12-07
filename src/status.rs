//! In-memory status of this process's service, rendered by `hya auto status`.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::Instant;

use crate::config::{Source, Trigger};

const KEPT_RUNS: usize = 20;

#[derive(Default)]
pub struct Status {
    pub config_error: Option<String>,
    /// When this process started the service.
    pub started: Option<Instant>,
    pub poller_active: bool,
    triggers: Vec<TriggerStatus>,
    running: Option<(String, String, Instant)>,
    runs: VecDeque<Run>,
}

struct TriggerStatus {
    id: String,
    summary: String,
    polled: Option<Instant>,
    error: Option<String>,
}

pub struct Run {
    trigger: String,
    label: String,
    session: String,
    finish: String,
    error: Option<String>,
    at: Instant,
}

impl Run {
    pub fn finished(
        trigger: &str,
        label: &str,
        session: String,
        finish: String,
        error: Option<String>,
    ) -> Self {
        Self {
            trigger: trigger.into(),
            label: label.into(),
            session,
            finish,
            error,
            at: Instant::now(),
        }
    }
}

impl Status {
    pub fn set_triggers(&mut self, triggers: &[Trigger]) {
        let mut old = std::mem::take(&mut self.triggers);
        self.triggers = triggers
            .iter()
            .map(|t| {
                let summary = match &t.source {
                    Source::Github { repo, events, .. } => {
                        format!("github {repo} [{}]", events.join(", "))
                    }
                    Source::Webhook { token } => format!(
                        "webhook POST /v2/bundles/anyin233%2Fauto/api/hooks/{}{}",
                        t.id,
                        if token.is_some() { "?token=…" } else { "" }
                    ),
                };
                let (polled, error) = old
                    .iter_mut()
                    .find(|s| s.id == t.id && s.summary == summary)
                    .map_or((None, None), |s| (s.polled, s.error.take()));
                TriggerStatus {
                    id: t.id.clone(),
                    summary,
                    polled,
                    error,
                }
            })
            .collect();
    }

    pub fn polled(&mut self, trigger: &str, error: Option<String>) {
        if let Some(t) = self.triggers.iter_mut().find(|t| t.id == trigger) {
            t.polled = Some(Instant::now());
            t.error = error;
        }
    }

    pub fn started(&mut self, trigger: &str, label: &str) {
        self.running = Some((trigger.into(), label.into(), Instant::now()));
    }

    pub fn record(&mut self, run: Run) {
        self.running = None;
        if self.runs.len() == KEPT_RUNS {
            self.runs.pop_front();
        }
        self.runs.push_back(run);
    }

    pub fn render(&self, version: &str) -> String {
        let Some(started) = self.started else {
            return format!("hya-auto {version}: service not started in this process\n");
        };
        // With no hya server running, the CLI answers from a service it just started.
        let mut out = format!(
            "hya-auto {version}, service up {}s\n",
            started.elapsed().as_secs()
        );
        if let Some(e) = &self.config_error {
            let _ = writeln!(out, "config error: {e}");
        }
        if self.triggers.is_empty() {
            out.push_str("no triggers configured (~/.config/hya/bundles/anyin233/auto.toml)\n");
        }
        let github = self
            .triggers
            .iter()
            .any(|t| t.summary.starts_with("github"));
        if github && !self.poller_active {
            out.push_str("poller: standby, another hya process holds the poller lock\n");
        }
        for t in &self.triggers {
            let _ = write!(out, "trigger {}: {}", t.id, t.summary);
            if let Some(at) = t.polled {
                let _ = write!(out, ", polled {}", ago(at));
            }
            if let Some(e) = &t.error {
                let _ = write!(out, ", error: {e}");
            }
            out.push('\n');
        }
        if let Some((trigger, label, since)) = &self.running {
            let _ = writeln!(out, "running: {trigger} {label} (started {})", ago(*since));
        }
        if !self.runs.is_empty() {
            out.push_str("recent runs:\n");
        }
        for r in self.runs.iter().rev() {
            let _ = write!(
                out,
                "  {} {} {} -> {}",
                ago(r.at),
                r.trigger,
                r.label,
                r.finish
            );
            if !r.session.is_empty() {
                let _ = write!(out, " session {}", r.session);
            }
            if let Some(e) = &r.error {
                let _ = write!(out, " error: {e}");
            }
            out.push('\n');
        }
        out
    }
}

fn ago(at: Instant) -> String {
    format!("{}s ago", at.elapsed().as_secs())
}
