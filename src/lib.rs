//! hya-auto: unattended event triggers for hya.
//!
//! A `Service` polls GitHub repository events and drains webhook deliveries; each matching
//! event starts a root session of the `hya-auto` agent through `TurnRunner.SpawnSessionAndRun`.
//! A `permission.ask` hook rejects prompts in those sessions, since nobody is there to answer.

mod config;
mod github;
mod status;
mod template;

use std::fs::File;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hya_bundle_sdk::conversion::{body, decode_body, json as attach_json};
use hya_bundle_sdk::dispatch::bundle::{bundle_api, hook, service};
use hya_bundle_sdk::dispatch::host::{bundle_storage, catalog_reader, session_store, turn_runner};
use hya_bundle_sdk::status::STATUS_NOT_FOUND;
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
            requires: [
                "SessionStore",
                "BundleStorage",
                "TurnRunner",
                "CatalogReader",
            ]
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
        let meta = ctx
            .host()
            .call(
                session_store::SESSION_METADATA,
                Packet::new(w::SessionRef { session }),
            )
            .await?;
        if meta.message.metadata.and_then(|m| m.agent).as_deref() == Some(AGENT) {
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
        let config = match load_config(ctx).await? {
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
        let interval = match load_config(ctx).await? {
            Err(e) => {
                shared.status().config_error = Some(e);
                Duration::from_secs(60)
            }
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
                if !polled.is_empty() {
                    if lock.is_none() {
                        lock = poller_lock();
                    }
                    shared.status().poller_active = lock.is_some();
                    if lock.is_some() {
                        for trigger in polled {
                            let result = poll(ctx, shared, trigger).await?;
                            shared.status().polled(&trigger.id, result.err());
                        }
                    }
                }
                Duration::from_secs(config.poll_interval_secs)
            }
        };
        let next = tokio::time::sleep(interval);
        tokio::pin!(next);
        loop {
            tokio::select! {
                () = ctx.cancellation().cancelled() => return Ok(()),
                () = &mut next => break,
                Some(job) = queue.recv() => {
                    if !run(ctx, shared, job).await? {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Only one hya process per user polls GitHub, so each event starts one session even when
/// `hya exec` or a driver loads this bundle beside the daemon.
fn poller_lock() -> Option<File> {
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?
        .join("hya-auto");
    std::fs::create_dir_all(&dir).ok()?;
    let file = File::create(dir.join("poller.lock")).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

/// Read new events for one GitHub trigger and run each match, advancing the stored cursor
/// after each event so a restart resumes where it stopped.
async fn poll(
    ctx: &CallContext<'_>,
    shared: &Shared,
    trigger: &Trigger,
) -> Result<Result<(), String>, CallError> {
    let Source::Github {
        repo,
        events,
        ignore_actors,
    } = &trigger.source
    else {
        return Ok(Ok(()));
    };
    let cursor = get_cursor(ctx, &trigger.id).await?;
    let after = match cursor {
        Some((r, id)) if r == *repo => id,
        // First poll, or the trigger now watches another repo: start from now.
        _ => {
            return Ok(match github::newest_id(repo).await {
                Ok(id) => put_cursor(ctx, &trigger.id, repo, id).await.map(Ok)?,
                Err(e) => Err(e),
            });
        }
    };
    let found = match github::events_after(repo, after).await {
        Ok(found) => found,
        Err(e) => return Ok(Err(e)),
    };
    for event in found {
        if let Some(context) =
            github::matching_context(&trigger.id, repo, events, ignore_actors, &event)
        {
            let label = format!(
                "{} {repo}#{}",
                context["event"].as_str().unwrap_or_default(),
                context["issue"]["number"]
            );
            if !run(
                ctx,
                shared,
                Job {
                    trigger: trigger.clone(),
                    label,
                    context,
                },
            )
            .await?
            {
                return Ok(Ok(()));
            }
        }
        put_cursor(ctx, &trigger.id, repo, event.id).await?;
    }
    Ok(Ok(()))
}

/// Start one session and wait for its turn. Returns false when the service is stopping.
async fn run(ctx: &CallContext<'_>, shared: &Shared, job: Job) -> Result<bool, CallError> {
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
        () = ctx.cancellation().cancelled() => return Ok(false),
        outcome = host.call(turn_runner::SPAWN_SESSION_AND_RUN, Packet::new(request)) => outcome,
    };
    let run = match outcome {
        Ok(reply) => {
            let o = reply.message;
            Run::finished(
                &t.id,
                &job.label,
                o.session,
                finish_reason(o.finish_reason),
                o.error,
            )
        }
        Err(e) => Run::finished(
            &t.id,
            &job.label,
            String::new(),
            "not started".into(),
            Some(e.message),
        ),
    };
    shared.status().record(run);
    Ok(true)
}

fn finish_reason(reason: i32) -> String {
    w::FinishReason::try_from(reason)
        .map_or("unknown", |r| {
            r.as_str_name().trim_start_matches("FINISH_REASON_")
        })
        .to_lowercase()
}

/// `Ok(Err(..))` is a user config error; `Err(..)` is a host failure.
async fn load_config(ctx: &CallContext<'_>) -> Result<Result<Config, String>, CallError> {
    let reply = ctx
        .host()
        .call(
            catalog_reader::BUNDLE_CONFIG,
            Packet::new(h::BundleConfigRequest {
                bundle: String::new(),
                field_mask: None,
            }),
        )
        .await?;
    let value: Value = decode_body(&reply, &reply.message.config)?.unwrap_or(Value::Null);
    Ok(Config::parse(value))
}

fn state_key(trigger: &str) -> h::StateKey {
    h::StateKey {
        bundle: BUNDLE_ID.into(),
        scope: "cursor".into(),
        key: trigger.into(),
    }
}

async fn get_cursor(
    ctx: &CallContext<'_>,
    trigger: &str,
) -> Result<Option<(String, u64)>, CallError> {
    let reply = ctx
        .host()
        .call(bundle_storage::GET_STATE, Packet::new(state_key(trigger)))
        .await?;
    let Some(entry) = &reply.message.entry else {
        return Ok(None);
    };
    let value: Value = decode_body(&reply, &entry.value)?.unwrap_or(Value::Null);
    Ok(value["repo"]
        .as_str()
        .zip(value["after"].as_u64())
        .map(|(r, id)| (r.to_owned(), id)))
}

async fn put_cursor(
    ctx: &CallContext<'_>,
    trigger: &str,
    repo: &str,
    after: u64,
) -> Result<(), CallError> {
    let mut request = Packet::new(h::PutStateRequest {
        key: Some(state_key(trigger)),
        ..Default::default()
    });
    request.message.value = Some(attach_json(
        &mut request,
        &json!({ "repo": repo, "after": after }),
    )?);
    ctx.host().call(bundle_storage::PUT_STATE, request).await?;
    Ok(())
}

hya_bundle_sdk::export_native_bundle_v3!(Auto, id = "anyin233/auto", version = "0.1.0");
