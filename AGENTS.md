# Repository Guidelines

## Project Structure & Module Organization

This is a single-crate Rust service for ASR/TTS over HTTP and Socket.IO. Source lives in `src/`: `main.rs`, `config.rs`, `http_routes.rs`, `socket/`, `session/`, and `providers/`. Tests live beside the code they exercise. Use `config.example.yaml` as the tracked configuration template; local `config.yaml` is ignored.

## Build, Test, and Development Commands

- `cargo run`: start the service.
- `cargo check`: quick type-check.
- `cargo test`: run all unit tests.
- `cargo fmt --check`: verify formatting.
- `cargo clippy --all-targets --all-features -- -D warnings`: run lint checks.

## Coding Style & Naming Conventions

Use standard Rust 2021 style and `cargo fmt`. Keep Socket.IO logic in `socket/`, session state in `session/`, transport behavior in `providers/`, and shared configuration in `AppConfig`. Provider endpoints, models, sample rates, and concurrency limits must come from `config.rs`, not hardcoded values. Use `snake_case` for functions/modules, `PascalCase` for types, and explicit error codes for client-visible failures.

## Testing Guidelines

Add focused unit tests beside changed logic. Test parsing, state transitions, URL conversion, text splitting, and error mapping without live Aliyun or vLLM services. Name tests descriptively, for example `partial_sections_keep_field_defaults`. Before handing off changes, run `cargo test`, `cargo check`, `cargo fmt --check`, and clippy.

## Commit & Pull Request Guidelines

Recent history uses Conventional Commit style, for example `refactor(providers): unify error handling, add concurrency control and tests`. Follow `type(scope): summary` with types such as `feat`, `fix`, `refactor`, `test`, `docs`, or `chore`. PRs should describe behavior changes, list validation commands, mention config changes, and link any related issue or task.

## Security & Configuration Tips

Do not commit `.env`, `config.yaml`, logs, or API keys. Use `DASHSCOPE_API_KEY` for secret injection in deployments. `SIME_CONFIG` may point to a non-default YAML file, and `RUST_LOG` may override `logging.filter`.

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
