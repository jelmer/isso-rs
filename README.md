# Isso – a commenting server similar to Disqus

Isso – *Ich schrei sonst* – is a lightweight commenting server.

This repository is a friendly fork of
[isso-comments/isso](https://github.com/isso-comments/isso) that ports the
Python server to Rust. The server binary is still called `isso`, and it
currently uses the same SQLite database format, JSON HTTP API and JavaScript
frontend as the Python server.

- Crate: [`isso` on crates.io](https://crates.io/crates/isso)
- Repository: [github.com/jelmer/isso-rs](https://github.com/jelmer/isso-rs)
- Upstream: [github.com/isso-comments/isso](https://github.com/isso-comments/isso)

## Relationship to upstream

The fork shares its git history with upstream Isso, and most of the design,
the JavaScript client and the documentation are the work of Martin
Zimmermann and the [Isso contributors](CONTRIBUTORS.md).

Version numbers are independent of upstream's; the Rust port started again
at 0.1.0, based on upstream 0.14.0.

## Features

- **Comments written in Markdown**, with XSS-safe HTML rendering (ammonia-
  based sanitiser).
- **SQLite backend** with the same schema the Python server uses — this
  fork can open a DB written by the Python server, and vice-versa.
- **Disqus / WordPress / generic-JSON importers** (`isso import`).
- **Admin UI** served from the same binary.
- **Configurable JS client** — the `static/js/` tree is unchanged from the
  Python repo and is served by `isso` itself or by any HTTP server you
  prefer.
- **Multi-site** via multiple `-c` flags; each site mounts at its
  `[general] name` slug.

## Getting started

### Via `cargo install` (released version, no checkout required)

```console
$ cargo install isso
```

Drops the binary in `~/.cargo/bin/isso`. The admin UI still needs the
`templates/` and (optionally) `static/` trees — clone the repo or copy
those directories alongside wherever you deploy the binary.

### From git (latest development version)

```console
$ cargo install --git https://github.com/jelmer/isso-rs
```

### From a checkout

```console
$ cargo build --release
```

Produces `./target/release/isso`. Requires a recent stable Rust toolchain
(1.70+). The build links against system SQLite via `sqlx`.

### Configuration

`isso` reads the same `isso.cfg` format as the Python server — a
documented reference file lives at `isso.cfg` in this repository.

```console
$ isso -c /path/to/isso.cfg
```

For multi-site deployments, pass `-c` multiple times; each config's
`[general] name` becomes the sub-path the site mounts under.

### Importing from another comment system

```console
$ isso -c isso.cfg import --type=auto export.xml
```

Supports Disqus XML, WordPress WXR, and the Isso-native generic JSON.

### Docker

Pre-built images are published to [GitHub Container Registry][ghcr] on
every push to `master` and on every tag. Tags:

- `ghcr.io/jelmer/isso-rs:latest` — rebuilt on every push to `master`
- `ghcr.io/jelmer/isso-rs:release` — latest semver-tagged release
- `ghcr.io/jelmer/isso-rs:{major}`, `:{major}.{minor}`, `:{version}` —
  pinned tags for stable deployments

[ghcr]: https://github.com/jelmer/isso-rs/pkgs/container/isso-rs

```console
$ docker run -p 8080:8080 \
    -v $PWD/config:/config -v $PWD/db:/db \
    ghcr.io/jelmer/isso-rs:release
```

To build locally from the repo's three-stage `Dockerfile` (Node → Rust →
Alpine runtime):

```console
$ make docker     # tags isso-rs:latest locally
$ docker run -p 8080:8080 -v $PWD/config:/config -v $PWD/db:/db isso-rs
```

## Differences from the upstream Python server

| Area | Status |
|---|---|
| SQLite schema + migrations | Identical — schema-equivalence is asserted by tests |
| JSON HTTP API | Identical for the endpoints the JS client calls |
| itsdangerous cookie format | Byte-compatible with Python for uncompressed payloads; interoperable for compressed payloads (valid DEFLATE, different bytes) |
| PBKDF2 hash output | Byte-identical to Python's `hashlib.pbkdf2_hmac` |
| Bloomfilter voter format | Byte-identical to Python's 256-byte, 11-probe SHA-256 scheme |
| Markdown renderer | `pulldown-cmark` + `ammonia` instead of `mistune` + `bleach`, configured to produce the same HTML for the default `strikethrough`, `subscript` and `superscript` plugins. The `table`, `footnotes`, `task_lists` and `def_list` plugins are approximated; other mistune plugins and the `misaka` renderer are rejected at startup |
| gevent / uWSGI deployment | Replaced by axum + tokio. The `unix:///path` listener format still works |
| WSGI entry points (`isso.run`, `isso.dispatch`) | Gone — the binary binds its own socket |
| Admin templates | Rendered by `minijinja` from the same HTML templates; minijinja HTML-escapes `/` which Jinja2 doesn't, so URL attribute values differ in incidental characters |

See `docs/porting-reference.md` for the full wire-compatibility
specification the port was built against.

## Tests

```console
$ cargo test
```

## Contributing

Issues and pull requests welcome at
[github.com/jelmer/isso-rs](https://github.com/jelmer/isso-rs). Frontend JS
lives under `static/js/`; the Rust crate sources live under
`src/`.

## License

MIT, see [LICENSE](LICENSE).
