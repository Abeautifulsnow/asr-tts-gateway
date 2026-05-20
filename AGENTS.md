# Repository Guidelines

## Project Overview

This repository contains `sime-asr-tts`, a single-crate Rust 2021 service for ASR/TTS over HTTP and Socket.IO. It uses Axum, Socketioxide, Tokio, Tokio Tungstenite, Reqwest, Serde, Serde YAML, and Tracing. The service is intended to remain Socket.IO v4 compatible with the existing `sime-web` frontend.

Core runtime paths:

- HTTP routes are exposed under `/voice/*`.
- Socket.IO traffic uses the `/audio` namespace.
- Provider integrations currently target vLLM and Aliyun DashScope.
- Runtime behavior is driven by `AppConfig` and YAML/env overrides.

## Project Structure

- `src/main.rs`: application bootstrap, configuration loading, logging, and server startup.
- `src/config.rs`: `AppConfig` and all runtime configuration defaults/parsing.
- `src/http_routes.rs`: HTTP API handlers.
- `src/error.rs`: shared application error mapping.
- `src/task.rs`: async task helpers.
- `src/socket/`: Socket.IO namespace, event handling, and audio gateway logic.
- `src/session/`: per-connection voice session state, turn taking, barge-in, and session types.
- `src/providers/`: ASR/TTS provider clients and provider-side text/audio behavior.
- `config.example.yaml`: tracked configuration template.
- `config.yaml`: local runtime configuration, intentionally ignored.
- `Dockerfile`: multi-stage production image build for container deployment.
- `.dockerignore`: Docker build context exclusions for local files, secrets, and generated artifacts.
- `.trellis/`: project workflow, task, and spec memory for AI-assisted development.

Keep module ownership clear: Socket.IO behavior belongs in `socket/`, session state belongs in `session/`, provider transport behavior belongs in `providers/`, and shared configuration belongs in `config.rs`.

## Setup And Runtime

- Install Rust with a stable toolchain that supports Rust 2021.
- Fetch dependencies and type-check with `cargo check`.
- Start the service with `cargo run`.
- By default the service listens on the configured `server.port` value, currently `9999` in `config.example.yaml`.
- Copy `config.example.yaml` to `config.yaml` for local overrides when needed.
- Use `SIME_CONFIG=/path/to/config.yaml` to point at a non-default config file.

Docker deployment:

```bash
docker build -t sime-asr-tts:latest .
docker run --rm -p 9999:9999 \
  -v "$PWD/config.yaml:/app/config.yaml:ro" \
  -e DASHSCOPE_API_KEY="your-api-key" \
  sime-asr-tts:latest
```

The container runs as root by default to avoid permission mismatches when mounting host directories for config or logs. Override `SIME_HEALTHCHECK_URL` only if the configured service port or health endpoint differs from the default.

Important environment variables:

- `SIME_CONFIG`: path to the YAML config file. If explicitly set, the file must exist.
- `RUST_LOG`: overrides `logging.filter` for Tracing `EnvFilter` output.
- `DASHSCOPE_API_KEY`: overrides `aliyun.dashscope_api_key`; use this for deployed secrets.

## Build, Test, And Quality Commands

- `cargo run`: start the service.
- `cargo check`: quick compile and type-check.
- `cargo test`: run all unit tests.
- `cargo fmt --check`: verify formatting.
- `cargo fmt`: apply standard formatting.
- `cargo clippy --all-targets --all-features -- -D warnings`: run lint checks with warnings denied.

Before handing off code changes, run:

```bash
cargo test
cargo check
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
```

## Coding Style

- Use standard Rust 2021 style and `cargo fmt`.
- Use `snake_case` for functions/modules and `PascalCase` for types.
- Prefer explicit, typed errors over stringly typed failures.
- Preserve client-visible error codes when changing error paths.
- Keep async code cancellation-aware; avoid blocking work on Tokio runtime threads.
- Do not add hardcoded provider endpoints, model names, sample rates, timeouts, or concurrency limits outside `config.rs`.
- Use existing provider/session abstractions before adding new ones.
- Add comments only when they clarify non-obvious protocol, concurrency, or provider behavior.

## Configuration Rules

Provider endpoints, models, sample rates, timeouts, logging behavior, and concurrency limits must be configurable through `AppConfig` unless there is a strong reason otherwise. When adding a config field:

- Update `src/config.rs`.
- Update `config.example.yaml`.
- Add or update unit tests for default values and partial YAML overrides.
- Mention the config change in the PR or handoff summary.

## Testing Guidelines

Add focused unit tests beside the changed logic. Prefer tests that do not require live Aliyun, DashScope, or vLLM services. Useful test targets include:

- YAML parsing and default merging.
- URL and WebSocket URL conversion.
- Provider text splitting and request construction.
- Session state transitions.
- Turn-taking and barge-in edge cases.
- Error mapping and client-visible error payloads.
- Timeout and retry decisions using controlled inputs.

Name tests descriptively, for example `partial_sections_keep_field_defaults`.

## Security And Secrets

- Never commit `.env`, `config.yaml`, logs, generated credentials, or API keys.
- Prefer `DASHSCOPE_API_KEY` for secret injection instead of storing secrets in YAML.
- Treat provider request/response logs carefully; avoid logging raw user audio, long transcripts, or secrets at high volume.
- Keep local diagnostic files out of the repository unless they are intentionally documented fixtures.

## Pull Request And Commit Guidelines

Use Conventional Commit style:

- `feat(scope): summary`
- `fix(scope): summary`
- `refactor(scope): summary`
- `test(scope): summary`
- `docs(scope): summary`
- `chore(scope): summary`

Recent example: `refactor(providers): unify error handling, add concurrency control and tests`.

PRs and handoffs should describe behavior changes, list validation commands, mention config changes, and link any related issue or Trellis task.

<!-- TRELLIS:START -->
# Trellis Instructions

These instructions are for AI assistants working in this project.

Use the `/trellis:start` command when starting a new session to:
- Initialize your developer identity
- Understand current project context
- Read relevant guidelines

Use `@/.trellis/` to learn:
- Development workflow (`workflow.md`)
- Project structure guidelines (`spec/`)
- Developer workspace (`workspace/`)

If you're using Codex, project-scoped helpers may also live in:
- `.agents/skills/` for reusable Trellis skills
- `.codex/agents/` for optional custom subagents

Keep this managed block so 'trellis update' can refresh the instructions.

<!-- TRELLIS:END -->
