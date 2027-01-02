# ox-codes

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust 1.97+](https://img.shields.io/badge/rust-1.97%2B-orange.svg)](https://www.rust-lang.org)
[![Docker ready](https://img.shields.io/badge/docker-ready-2496ED.svg)](Dockerfile)

Analyze local code and preview structural edits from the command line. The HTTP service also offers code search, cached analysis and explicit write access for rewrites. Both interfaces use the same engines built on [ripgrep](https://github.com/BurntSushi/ripgrep), [tree-sitter](https://tree-sitter.github.io) and [ast-grep](https://ast-grep.github.io).

## Why use it

- **Language-aware search** — scope regex matches to function bodies, class blocks, or any named AST region across 15 languages.
- **Shape-based queries** — match by AST structure (`func $N($$$) error`) instead of text, with wildcard captures.
- **Structural rewrite** — search-and-replace at the AST level; preview as a unified diff before applying.
- **Dataflow analysis** — detect dead stores, unused variables, and tainted data flows (source→sink) without spinning up a compiler.
- **Zero state, zero auth** — stateless HTTP service; mount the directories you want analyzed and call the API.
- **Warm-cache speed** — scoped-search and dataflow results are cached per repo, keyed on each file's mtime+size and invalidated on change, so repeat queries on an unchanged tree return from cache (sub-millisecond) instead of re-parsing.

## Quick start

### Local commands

```sh
cargo install ox-codes --locked
ox-codes analyze --language go ./pkg
ox-codes analyze --language python .
ox-codes rewrite -l python -p 'print($X)' -r 'log($X)' . | jq -r '.files[].diff'
```

Both commands scan a directory (the current directory by default) and print one JSON response. They run once without starting a server or maintaining a cache. Invalid input exits with a nonzero status and a diagnostic on stderr. A successful scan can include findings.

* `analyze` returns the [dataflow response](docs/API.md) for Go or Python. Check `package_variables` for reads in other files. An unobserved variable may still have callers outside the scan.
* `rewrite` previews a structural pattern (`--pattern`) and replacement (`--rewrite`). It leaves files unchanged and has no `--apply` option. Quote both arguments to keep the shell from expanding captures. Review the resulting diff and test edits before applying them elsewhere.

Use `--file-glob` and `--exclude-glob` to narrow the scan, or `--max-files` and `--max-results` to set a budget. The [API limits](docs/API.md) also apply here. Rewrite checks the match budget after each file. Inspect `files_truncated` and the relevant `truncated`, `package_variables_truncated`, `matches_truncated` or `rejected` fields before drawing conclusions from a partial scan.

### HTTP service

```sh
git clone https://github.com/anatolykoptev/ox-codes
cd ox-codes
make build   # cargo build --workspace  (requires Rust 1.97+)
make test    # cargo test --workspace
cargo run -p ox-codes -- serve --port 8902   # start the HTTP service
```

Then send a search request:

```sh
curl -s -X POST http://127.0.0.1:8902/search \
  -H 'Content-Type: application/json' \
  -d '{"root":"/path/to/repo","pattern":"FIXME","language":"go"}' | jq .
```

Response:

```json
{
  "matches": [
    { "file": "cmd/main.go", "line": 42, "text": "// FIXME: handle error" }
  ],
  "total_matches": 1,
  "truncated": false,
  "duration_ms": 8
}
```

## Endpoints

| Endpoint | Engine | Use case |
|---|---|---|
| `POST /search` | ripgrep | Grep-like text/regex search across a directory tree |
| `POST /search/scoped` | tree-sitter + regex | Regex restricted to named AST regions (functions, classes, …) |
| `POST /search/structural` | ast-grep | Pattern match by AST shape with `$WILDCARD` captures |
| `POST /rewrite` | ast-grep | Structural search-and-replace; returns unified diff per file |
| `POST /dataflow/analyze` | custom IL/CFG | Dead stores, unused variables (Go, Python) |
| `POST /dataflow/taint` | custom IL/CFG | Taint tracking source→sink with built-in or custom rules |
| `GET /health` | — | Liveness probe |
| `GET /cache/stats` | — | Hit/miss counters + entry counts for the scoped and dataflow result caches |

All search endpoints support `expand` (`"none"` / `"function"` / `"block"`) and `max_tokens` for returning full enclosing AST blocks instead of single matched lines.

## Configuration

The service listens on the port given by `--port` (8902 in the examples). Cache limits are set through environment variables: `OX_CODES_SCOPE_CACHE_BYTES`, `OX_CODES_SCOPE_CACHE_TTL_SECS`, `OX_CODES_DATAFLOW_CACHE_BYTES`, `OX_CODES_DATAFLOW_CACHE_ENTRIES` and `OX_CODES_DATAFLOW_CACHE_TTL_SECS`; `GET /cache/stats` shows the live counters.

## Documentation

- **[`docs/API.md`](docs/API.md)** — full request/response schemas with examples for every endpoint.
- **[`docs/EXAMPLES.md`](docs/EXAMPLES.md)** — end-to-end usage scenarios: auth-function discovery, error-pattern refactor, unused-variable sweep, taint trace.
- **[`docs/INTEGRATION.md`](docs/INTEGRATION.md)** — consumer contract: filesystem mount conventions, path pitfalls, Docker volume wiring.
- **[`docs/ROADMAP.md`](docs/ROADMAP.md)** — phase status; what is done and what is next.

## Languages supported

Scoped and structural search: Go, Python, TypeScript, JavaScript, Rust, Java, C, C++, Ruby, C#, PHP, Svelte, Astro, Bash, Lua.

Dataflow (analyze + taint): Go, Python. Additional languages tracked in [`docs/ROADMAP.md`](docs/ROADMAP.md).

## Crate layout

| Crate | Role |
|---|---|
| [`crates/core`](crates/core) | Search engine: grep, scoped, structural, rewrite, expand |
| [`crates/langs`](crates/langs) | Tree-sitter language scopes (15 languages) |
| [`crates/dataflow`](crates/dataflow) | IL builder, CFG, def-use chains, taint engine |
| [`crates/server`](crates/server) | axum HTTP handlers |
| [`src/`](src) | Binary entrypoint (`ox-codes` CLI) |

## Acknowledgements

Built on top of excellent open-source work:

- [ripgrep](https://github.com/BurntSushi/ripgrep) — fast regex search across file trees
- [tree-sitter](https://tree-sitter.github.io) — incremental, error-tolerant parsing for 15+ languages
- [ast-grep](https://ast-grep.github.io) — AST pattern matching and rewriting

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Please follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

MIT — see [LICENSE](LICENSE). All documents are listed in [docs/INDEX.md](docs/INDEX.md).
