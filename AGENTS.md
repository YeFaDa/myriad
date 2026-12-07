# AGENTS.md — Myriad Engineering Guide

## 1. Project Overview & Crate Dependency Discipline

Myriad is a native **Coding & Cyber Swarm Agent** written in Rust (2024 edition):
- **CLI / TUI / Web**: `myriad` (`crates/myriad-cli`, `crates/myriad-tui`, `crates/myriad-web`)
- **Daemon**: `myriadd` (`crates/myriad-daemon`)

**Strict one-way crate dependency graph (no cycles):**
```text
myriad-wire → myriad-tools → myriad-core → myriad-swarm → myriad-daemon → myriad-tui / myriad-web / myriad-cli
```

---

## 2. Build & Test

```bash
cargo test --workspace
# or with Nix:
nix develop -c cargo test --workspace
```

**Engineering rules:**
1. Every change must pass `cargo test --workspace` with **0 compiler warnings**.
2. Never commit API keys, tokens, or local user configs.
3. Preserve Prompt Caching: keep static system prompts and tool schemas at the prefix; append dynamic state (time, Board Delta, `<plan_review>`) at the end.
4. Read the target module before editing, and prefer small, testable vertical changes.
5. Frontends (TUI and Web Hub) consume `myriad_core::stream::TurnEvent` uniformly — derive tool summaries, bounded previews, and inline diffs in the kernel rather than duplicating parsing logic in UIs.
