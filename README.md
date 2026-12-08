<p align="center"><img src="assets/banner.svg" alt="findex core" width="100%"></p>

<p align="center"><a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a> <img src="https://img.shields.io/badge/Rust-1.97-b7410e?logo=rust&logoColor=white" alt="Language"> <img src="https://img.shields.io/badge/status-alpha-orange" alt="Status: alpha"> <a href="https://findex-search.github.io"><img src="https://img.shields.io/badge/docs-findex-search.github.io-2563eb" alt="Docs"></a> <img src="https://img.shields.io/badge/AI--assisted-yes-8b5cf6" alt="AI-assisted"></p>

# findex core

findex core libraries: the findex.v1 protocol, Catalog (SQLite), Search Engine, sync and the Module interface (WIT).

Part of **[findex](https://github.com/findex-search)**, a self-hosted, multi-device file search: Agents on Windows, Linux and Android report their files to one Server, which you search from a web UI, the CLI, AI assistants (MCP) or the Everything app (works with the Everything app by voidtools).

## What's inside

| Crate | Role |
| :--- | :--- |
| `findex-proto` | The `findex.v1` protocol (Protobuf, compiled with pure-Rust `protox`) |
| `findex-core` | Shared types and the in-memory query model |
| `findex-catalog` | The Catalog: Users, Devices, Volumes, Entries in SQLite |
| `findex-engine` | The Search Engine over the Catalog |
| `findex-sync` | Agent ↔ Server sync: enrollment, Hello, Reconcile, Batches, Cursors |
| `findex-corpus`, `findex-bench` | Synthetic corpora and benchmarks |
| `wit/module.wit` | The interface every findex Module implements |

Other findex repos depend on these crates by git tag:

```toml
findex-proto = { git = "https://github.com/findex-search/findex-core", tag = "v0.1.0" }
```

## Build

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Docs

Architecture, glossary, threat model and operations: **https://findex-search.github.io**

> [!NOTE]
> **AI disclosure.** findex is written largely by AI coding agents (Claude, Codex) under the
> direction and review of a human maintainer. Every change goes through strict lints, tests and
> independent AI audits before release, but read the code and keep backups before you trust it
> with your data.

## License

MIT. See [LICENSE](LICENSE).
