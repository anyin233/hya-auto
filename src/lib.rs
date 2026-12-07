//! hya-auto: unattended event triggers for hya.
//!
//! A `Service` polls GitHub repository events and drains webhook deliveries; each matching
//! event starts a root session of the `hya-auto` agent through `TurnRunner.SpawnSessionAndRun`.
//! A `permission.ask` hook rejects prompts in those sessions, since nobody is there to answer.

mod config;
mod github;
mod state;
mod status;
mod template;

use std::fs::File;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hya_bundle_sdk::conversion::{body, decode_body, json as attach_json};
use hya_bundle_sdk::dispatch::bundle::{bundle_api, hook, service};
use hya_bundle_sdk::dispatch::host::{catalog_reader, session_store, turn_runner};
use hya_bundle_sdk::status::{STATUS_NOT_FOUND, STATUS_RESOURCE_EXHAUSTED, STATUS_TRY_AGAIN};
use hya_bundle_sdk::wire::{self as w, bundle as b, handshake as hs, host as h};
use hya_bundle_sdk::{
    AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router, ServiceTask,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use config::{Config, Source, Trigger};
use status::{Run, Status};

pub const BUNDLE_ID: &str = "anyin233/auto";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The agent every trigger runs; the permission hook keys on it.
pub const AGENT: &str = "hya-auto";

const SERVICE: u64 = 1;
const HOOK: u64 = 2;
const API: u64 = 3;
const QUEUE: usize = 64;

type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

/// One session to start.
struct Job {
    trigger: Trigger,
    label: String,
    context: Value,
}

#[derive(Default)]
struct Shared {
    status: Mutex<Status>,
    queue: Mutex<Option<mpsc::Sender<Job>>>,
}

impl Shared {
    fn status(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Auto {
    shared: Arc<Shared>,
    worker: Mutex<Option<ServiceTask>>,
}

impl BundleAuthor for Auto {
    fn new() -> Self {
        Self {
            shared: Arc::default(),
            worker: Mutex::default(),
        }
    }

    fn describe(&self) -> hs::DescribeResponse {
        use hs::registration::Descriptor;
        let endpoint = |id: &str, path: &str, description: &str| b::Endpoint {
            id: id.into(),
            method: w::HttpMethod::Post as i32,
            scope: b::ApiScope::Global as i32,
            path: path.into(),
            description: description.into(),
        };
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: ["SessionStore", "TurnRunner", "CatalogReader"]
                .map(|name| hs::InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision: 1,
                    min_host_release: None,
                })
                .into(),
            exports: vec![hs::Export {
                interface: "hya.native.v3.bundle.Service".into(),
                interface_id: service::ID,
                revision: service::REVISION,
                handle: SERVICE,
                name: "auto".into(),
                ..Default::default()
            }],
            registrations: vec![
                hs::Registration {
                    handle: HOOK,
                    interface_id: hook::ID,
                    descriptor: Some(Descriptor::Hook(b::HookRegistration {
                        interests: vec![b::HookInterest {
                            point: b::HookPoint::PermissionAsk as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                },
                hs::Registration {
                    handle: API,
                    interface_id: bundle_api::ID,
                    descriptor: Some(Descriptor::Api(b::ApiRegistration {
                        endpoints: vec![
                            endpoint(
                                "hook",
                                "/hooks/{trigger}",
                                "Deliver a JSON payload to a webhook trigger.",
                            ),
                            endpoint(
                                "status",
                                "/status",
                                "Report triggers, the poller and recent runs.",
                            ),
                        ],
                    })),
                },
            ],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bundle_sdk::register_interface!(router, service);
        hya_bundle_sdk::register_interface!(router, hook);
        hya_bundle_sdk::register_interface!(router, bundle_api);
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for Auto {
    async fn start(
        &self,
        ctx: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<w::Empty> {
        self.shared.status().started = Some(std::time::Instant::now());
        let (tx, rx) = mpsc::channel(QUEUE);
        *self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(tx);
        let shared = Arc::clone(&self.shared);
        let task =
            ctx.spawn_service(move |ctx| Box::pin(async move { work(ctx, &shared, rx).await }))?;
        *self.worker.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Reply<w::Empty> {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let task = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.stop().await?;
        }
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Reply<b::HealthResponse> {
        let running = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|t| !t.is_finished());
        let error = self.shared.status().config_error.clone();
        Ok(Packet::new(b::HealthResponse {
            healthy: running && error.is_none(),
            status: match (running, error) {
                (false, _) => "stopped".into(),
                (true, Some(e)) => format!("config error: {e}"),
                (true, None) => "running".into(),
            },
            details: None,
        }))
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for Auto {
    async fn intercept(
        &self,
        ctx: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Reply<b::InterceptResponse> {
        let mut reply = Packet::<b::InterceptResponse, AttachmentData>::default();
        let (Some(b::intercept_request::Input::PermissionAsk(_)), Some(session)) =
            (&request.message.input, request.message.session)
        else {
            return Ok(reply);
        };
        if in_auto_run(ctx, session).await? {
            reply.message.outcome = Some(b::intercept_response::Outcome::PermissionAsk(w::PermissionOutcome {
                decision: w::PermissionDecision::Reject as i32,
                feedback: Some(
                    "hya-auto runs unattended, so nobody can approve this. Continue without it; \
                     the operator can allow it with a rule in permissions.toml."
                        .into(),
                ),
            }));
        }
        Ok(reply)
    }
}

impl bundle_api::Handler<CallContext<'_>, AttachmentData> for Auto {
    async fn handle(
        &self,
        ctx: &CallContext<'_>,
        request: Packet<b::HandleRequest, AttachmentData>,
    ) -> Reply<w::BundleApiResult> {
        let (status, payload) = match request.message.api.as_str() {
            "hook" => self.deliver(ctx, &request).await?,
            "status" => {
                let text = self.shared.status().render(VERSION);
                (200, json!({ "stdout": text, "stderr": "", "exit_code": 0 }))
            }
            _ => return Err(STATUS_NOT_FOUND.into()),
        };
        let mut reply = Packet::new(w::BundleApiResult {
            status,
            ..Default::default()
        });
        reply.message.body = Some(attach_json(&mut reply, &payload)?);
        Ok(reply)
    }
}

impl Auto {
    /// Queue a webhook delivery for its trigger.
    async fn deliver(
        &self,
        ctx: &CallContext<'_>,
        request: &Packet<b::HandleRequest, AttachmentData>,
    ) -> Result<(u32, Value), CallError> {
        let id = request
            .message
            .path_params
            .get("trigger")
            .cloned()
            .unwrap_or_default();
        let config = match load_config(ctx).await {
            Ok(config) => config,
            Err(e) => {
                return Ok((
                    503,
                    json!({ "error": format!("hya-auto config error: {e}") }),
                ));
            }
        };
        let Some(trigger) = config
            .trigger(&id)
            .filter(|t| matches!(t.source, Source::Webhook { .. }))
        else {
            return Ok((
                404,
                json!({ "error": format!("no webhook trigger `{id}`") }),
            ));
        };
        let mut query = request.message.query.clone();
        let token = query.remove("token");
        if let Source::Webhook {
            token: Some(expected),
        } = &trigger.source
            && token.as_deref() != Some(expected.as_str())
        {
            return Ok((
                401,
                json!({ "error": "missing or wrong `token` query parameter" }),
            ));
        }
        let payload: Value = body(request, &request.message.body)?;
        let job = Job {
            trigger: trigger.clone(),
            label: format!("webhook {id}"),
            context: json!({ "trigger": id, "event": "webhook", "body": payload, "query": query }),
        };
        let queue = self
            .shared
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let not_running = (
            503,
            json!({ "error": "hya-auto service is not running in this hya process" }),
        );
        let Some(queue) = queue else {
            return Ok(not_running);
        };
        Ok(match queue.try_send(job) {
            Ok(()) => (202, json!({ "queued": true, "trigger": id })),
            Err(mpsc::error::TrySendError::Full(_)) => {
                (429, json!({ "error": "hya-auto queue is full" }))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => not_running,
        })
    }
}

/// Service loop: poll GitHub triggers every interval, and run queued webhook jobs in between.
async fn work(
    ctx: &CallContext<'_>,
    shared: &Shared,
    mut queue: mpsc::Receiver<Job>,
) -> Result<(), CallError> {
    let mut lock: Option<File> = None;
    loop {
        let config = load_config(ctx).await;
        let interval = Duration::from_secs(config.as_ref().map_or(60, |c| c.poll_interval_secs));
        match config {
            Err(e) => shared.status().config_error = Some(e),
            Ok(config) => {
                {
                    let mut st = shared.status();
                    st.config_error = None;
                    st.set_triggers(&config.triggers);
                }
                let polled: Vec<_> = config
                    .triggers
                    .iter()
                    .filter(|t| matches!(t.source, Source::Github { .. }))
                    .collect();
                if !polled.is_empty() && lock.is_none() {
                    match state::poller_lock() {
                        Ok(l) => lock = l,
                        Err(e) => shared.status().config_error = Some(e),
                    }
                }
                shared.status().poller_active = lock.is_some();
                if lock.is_some() {
                    for trigger in polled {
                        let result = tokio::select! {
                            () = ctx.cancellation().cancelled() => return Ok(()),
                            result = poll(ctx, shared, trigger) => result,
                        };
                        match result {
                            Polled::Stopping => return Ok(()),
                            Polled::Done(r) => shared.status().polled(&trigger.id, r.err()),
                        }
                    }
                }
            }
        }
        let next = tokio::time::sleep(interval);
        tokio::pin!(next);
        loop {
            tokio::select! {
                () = ctx.cancellation().cancelled() => return Ok(()),
                () = &mut next => break,
                Some(job) = queue.recv() => {
                    if run(ctx, shared, job).await == Ran::Stopping {
                        return Ok(());
                    }
                }
            }
        }
    }
}

enum Polled {
    Done(Result<(), String>),
    Stopping,
}

/// Read the trigger's event window and run each unseen match in order, recording each event
/// as seen once handled so a restart resumes where it stopped.
async fn poll(ctx: &CallContext<'_>, shared: &Shared, trigger: &Trigger) -> Polled {
    let Source::Github {
        repo,
        events,
        ignore_actors,
    } = &trigger.source
    else {
        return Polled::Done(Ok(()));
    };
    let found = match github::issue_events(repo).await {
        Ok(window) => state::Seen::load(&trigger.id).map(|seen| (window, seen)),
        Err(e) => Err(e),
    };
    let (window, seen) = match found {
        Ok(found) => found,
        Err(e) => return Polled::Done(Err(e)),
    };
    let Some(mut seen) = seen.filter(|s| s.repo == *repo) else {
        // First poll, or the trigger now watches another repo: start from now.
        let mut seen = state::Seen {
            repo: repo.clone(),
            ids: window.events.iter().map(|e| e.id).collect(),
        };
        return Polled::Done(seen.save(&trigger.id));
    };
    let overflowed = !window.complete
        && !seen.ids.is_empty()
        && window.events.iter().all(|e| !seen.ids.contains(&e.id));
    for event in &window.events {
        if seen.ids.contains(&event.id) {
            continue;
        }
        if let Some(context) =
            github::matching_context(&trigger.id, repo, events, ignore_actors, event)
        {
            let label = format!(
                "{} {repo}#{}",
                context["event"].as_str().unwrap_or_default(),
                context["issue"]["number"]
            );
            let job = Job {
                trigger: trigger.clone(),
                label,
                context,
            };
            match run(ctx, shared, job).await {
                Ran::Done => {}
                Ran::Retry => {
                    return Polled::Done(Err(
                        "hya refused or interrupted the run; it runs again on the next poll".into(),
                    ));
                }
                Ran::Stopping => return Polled::Stopping,
            }
        }
        seen.ids.insert(event.id);
        if let Err(e) = seen.save(&trigger.id) {
            return Polled::Done(Err(e));
        }
    }
    Polled::Done(if overflowed {
        Err("more than 300 repository events since the last poll; older ones were missed".into())
    } else {
        Ok(())
    })
}

#[derive(PartialEq)]
enum Ran {
    Done,
    /// The host refused or interrupted the run for a passing reason; run the event again.
    Retry,
    Stopping,
}

/// Start one session and wait for its turn.
async fn run(ctx: &CallContext<'_>, shared: &Shared, job: Job) -> Ran {
    let t = &job.trigger;
    let request = h::SpawnSessionAndRunRequest {
        parent: None,
        agent: AGENT.into(),
        model: t.model.as_ref().map(|(provider, model)| w::ModelRef {
            provider: provider.clone(),
            model: model.clone(),
            reasoning: None,
        }),
        workdir: Some(t.workdir.as_os_str().as_encoded_bytes().to_vec()),
        title: Some(format!("hya-auto: {}", job.label)),
        prompt: template::render(&t.prompt, &job.context),
        ..Default::default()
    };
    shared.status().started(&t.id, &job.label);
    let host = ctx.host();
    let outcome = tokio::select! {
        () = ctx.cancellation().cancelled() => return Ran::Stopping,
        outcome = host.call(turn_runner::SPAWN_SESSION_AND_RUN, Packet::new(request)) => outcome,
    };
    let (session, finish, error, ran) = match outcome {
        Ok(reply) => {
            let o = reply.message;
            let cancelled = o.finish_reason == w::FinishReason::Cancelled as i32;
            let ran = if cancelled && draining(ctx).await {
                Ran::Retry
            } else {
                Ran::Done
            };
            (o.session, finish_reason(o.finish_reason), o.error, ran)
        }
        Err(e) => {
            let passing = matches!(e.code, STATUS_TRY_AGAIN | STATUS_RESOURCE_EXHAUSTED)
                || draining(ctx).await;
            let ran = if passing { Ran::Retry } else { Ran::Done };
            (String::new(), "not started".into(), Some(e.message), ran)
        }
    };
    shared
        .status()
        .record(Run::finished(&t.id, &job.label, session, finish, error));
    ran
}

/// Whether the host is shutting down, which cancels running turns and refuses new ones.
async fn draining(ctx: &CallContext<'_>) -> bool {
    ctx.host()
        .call(turn_runner::DRAIN_CAUSE, Packet::new(w::Empty {}))
        .await
        .is_ok_and(|r| r.message.cause.is_some())
}

fn finish_reason(reason: i32) -> String {
    w::FinishReason::try_from(reason)
        .map_or("unknown", |r| {
            r.as_str_name().trim_start_matches("FINISH_REASON_")
        })
        .to_lowercase()
}

/// The parsed config, or why it cannot be used. The host fails the call itself when the
/// file is not valid TOML or an `{env:..}`/`{file:..}` value cannot be resolved.
async fn load_config(ctx: &CallContext<'_>) -> Result<Config, String> {
    let request = Packet::new(h::BundleConfigRequest {
        bundle: String::new(),
        field_mask: None,
    });
    let reply = ctx
        .host()
        .call(catalog_reader::BUNDLE_CONFIG, request)
        .await
        .map_err(|e| e.message)?;
    let value: Option<Value> = decode_body(&reply, &reply.message.config).map_err(|e| e.message)?;
    Config::parse(value.unwrap_or(Value::Null))
}

/// Whether the session, or a session it descends from, runs the hya-auto agent.
async fn in_auto_run(ctx: &CallContext<'_>, mut session: String) -> Result<bool, CallError> {
    // Subagent nesting is far shallower; the bound only guards against a cycle.
    for _ in 0..32 {
        let meta = ctx
            .host()
            .call(
                session_store::SESSION_METADATA,
                Packet::new(w::SessionRef { session }),
            )
            .await?
            .message
            .metadata
            .unwrap_or_default();
        if meta.agent.as_deref() == Some(AGENT) {
            return Ok(true);
        }
        match meta.parent {
            Some(parent) => session = parent,
            None => return Ok(false),
        }
    }
    Ok(false)
}

hya_bundle_sdk::export_native_bundle_v3!(Auto, id = "anyin233/auto", version = "0.1.1");
