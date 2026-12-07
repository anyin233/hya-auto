# hya-auto

Unattended event triggers for [hya](https://github.com/chrono-foundry/hya). hya-auto watches GitHub repositories and accepts webhooks; each matching event starts a new hya session that works on it without a human, for example triaging every new issue in a repository.

- **GitHub source:** polls a repository's [events](https://docs.github.com/en/rest/activity/events) through your `gh` login and fires on issue events such as `issues.opened` or `issue_comment.created`.
- **Webhook source:** fires on a JSON `POST` to the hya server.
- **Unattended runs:** each event runs the bundle's `hya-auto` agent in a new session in the trigger's working directory. Permission prompts in those sessions are rejected automatically, so a run never waits for a person. Grant what the agent may do with rules in `permissions.toml`.

hya-auto is a native ABI v3 bundle (`anyin233/auto`) for hya 0.59.2 or newer on `x86_64-unknown-linux-gnu`.

## Install

```sh
hya bundle registry add anyin233 https://raw.githubusercontent.com/anyin233/hya-auto/main/registry
hya bundle install --registry anyin233 anyin233/auto -y
```

Or install a downloaded release archive directly:

```sh
hya bundle install -y ./anyin233-auto-0.1.0-x86_64-unknown-linux-gnu.hyabundle
```

The bundle installs at trust tier `local`, the tier for community bundles, and does not need hya's `full` tool plane.

## Configure

Create `~/.config/hya/bundles/anyin233/auto.toml` (start from [`bundle/config.example.toml`](bundle/config.example.toml)):

```toml
poll_interval_secs = 60

[[triggers]]
id = "triage"
source = "github"
repo = "owner/name"
workdir = "/home/me/src/name"     # a checkout of the repository
events = ["issues.opened"]
```

hya-auto re-reads the file before every poll and webhook delivery, so edits apply without a restart. `hya auto status` shows configuration errors.

| Key | Applies to | Meaning |
| --- | --- | --- |
| `poll_interval_secs` | file | Seconds between GitHub polls. Default and minimum `60`, the Events API poll interval. |
| `id` | trigger | Unique name, `[A-Za-z0-9_-]`. Part of the webhook URL. Required. |
| `source` | trigger | `github` or `webhook`. Required. |
| `workdir` | trigger | Absolute directory the session runs in. Required. |
| `model` | trigger | `provider/model` for the session. Default: hya's `default_model`. |
| `prompt` | trigger | Prompt template; see [Prompt templates](#prompt-templates). Default for `github`: the built-in [triage prompt](bundle/prompts/github-triage.md). Required for `webhook`. |
| `repo` | `github` | `owner/name`. Required. |
| `events` | `github` | `<event>.<action>` names: `issues.opened`, `issues.reopened`, `issues.edited`, `issues.labeled`, `issue_comment.created`, … Default `["issues.opened"]`. Pull requests are skipped. |
| `ignore_actors` | `github` | GitHub logins whose events are skipped. |
| `token` | `webhook` | Shared secret that callers pass as `?token=`. When unset, the webhook accepts any caller that can reach the server. |

String values accept hya's `{env:VAR}` and `{file:path}` interpolation, so secrets can stay out of the file.

### Permissions

hya-auto sessions answer every permission prompt with a rejection. Allow exactly what the agent needs. The built-in triage prompt reads the issue with `gh issue view`, writes its comment to `.hya-auto/comment.md` in the checkout, and posts it with `gh issue comment --body-file`, so it needs these three rules for the checkout:

```sh
hya permissions add allow 'Bash(gh issue view *)' --project /home/me/src/name
hya permissions add allow 'Bash(gh issue comment *)' --project /home/me/src/name
hya permissions add allow 'Write(.hya-auto/*)' --project /home/me/src/name
```

A file keeps the comment out of the shell command: hya does not match a multi-line command such as a heredoc against a `*` rule. Add `.hya-auto/` to the checkout's `.git/info/exclude`.

The agent uses the `gh` account that the hya server's environment is logged in to. If a trigger listens to `issue_comment.created`, add that account to `ignore_actors`; otherwise the agent's own comments trigger new runs.

## Run around the clock

Triggers run inside the hya server. `hya` starts one on demand, but it does not restart after a crash or reboot. To keep one running, use a systemd user unit:

```ini
# ~/.config/systemd/user/hya-server.service
[Unit]
Description=hya server

[Service]
ExecStart=%h/.local/bin/hya server run --bind 127.0.0.1:8080
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
systemctl --user enable --now hya-server
loginctl enable-linger "$USER"   # keep it running after logout
```

Only one hya process per user polls GitHub: the first one to take the lock `$XDG_STATE_HOME/hya-auto/poller.lock` (default `~/.local/state/hya-auto/`). Other processes, such as `hya exec`, stand by.

## Use

```sh
hya auto status
```

The status lists the triggers, the last poll of each GitHub trigger and any error, the run in progress, and the last 20 runs with their session ids. Open a run's session in the TUI to read what the agent did.

### GitHub triggers

The first poll after you add a trigger records where the repository's event stream ends and fires on nothing; later events fire in order. hya-auto saves its position after each event, so a restart resumes where it stopped. An event that was running when the server stopped runs again. GitHub can delay events in the Events API by a few minutes.

### Webhook triggers

```sh
curl -X POST -H 'content-type: application/json' \
  -d '{"service": "api", "status": "deployed"}' \
  "http://127.0.0.1:8080/v2/bundles/anyin233%2Fauto/api/hooks/deploy?token=$TOKEN"
# {"queued":true,"trigger":"deploy"}   HTTP 202
```

| Status | Meaning |
| --- | --- |
| `202` | Queued. Runs start one at a time, in order. |
| `401` | `token` is missing or wrong. |
| `404` | No webhook trigger has this id. |
| `429` | 64 deliveries are already waiting. |
| `503` | The configuration has an error, or hya-auto is not running in this process. |

The body must be JSON. The hya server listens on loopback and has no authentication of its own, so do not expose it to the internet. GitHub-style signed webhooks need a relay in front that checks `X-Hub-Signature-256` and forwards the JSON body, because hya does not pass request headers to bundles.

### Prompt templates

`{{path}}` inserts the value at a dotted path in the event context. Strings are inserted as-is, objects and arrays as JSON, and missing values as nothing.

| Source | Context |
| --- | --- |
| `github` | `trigger`, `event` (e.g. `issues.opened`), `repo`, `actor`, `issue` (GitHub issue object: `issue.number`, `issue.title`, `issue.body`, `issue.html_url`, …), `comment` (for `issue_comment.*`), `payload` (the raw event payload). |
| `webhook` | `trigger`, `event` (`webhook`), `body` (the posted JSON), `query` (query parameters other than `token`). |

## Develop

Requires Rust 1.100.1 (pinned in `rust-toolchain.toml`), `gh`, and `hya`.

```sh
./scripts/fetch-sdk.sh        # unpack the ABI v3 SDK from the hya release into .sdk/
cargo test
./scripts/package.sh          # build, hya bundle verify --strict, pack into dist/
hya bundle install -y dist/anyin233-auto-*.hyabundle
```

### Release

1. Bump `version` in `Cargo.toml`, `bundle/bundle.yaml` and the `export_native_bundle_v3!` line of `src/lib.rs`.
2. Tag and push `vX.Y.Z`. The release workflow builds the archive and attaches it to a GitHub release.
3. Add the release to the registry and commit it:
   ```sh
   ./scripts/registry.py X.Y.Z
   ```

## License

MIT
