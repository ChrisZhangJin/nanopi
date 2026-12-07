# Fork workflow

This fork keeps the upstream project name, license, author attribution and
release links. Local changes live on `fork/terminal-memory-controls`; `main`
tracks the upstream repository and is kept free of fork commits.

| Remote | Purpose |
| --- | --- |
| `upstream` | ChrisZhangJin/nanopi; source of upstream changes |
| `origin` | Your personal GitHub fork; push feature branches here |

The former `origin` has been renamed to `upstream`. Its existing fetch mirror
is preserved. Add your own fork when its URL is known:

```sh
git remote add origin https://github.com/YOUR_ACCOUNT/nanopi.git
git config --local remote.pushDefault origin
git push -u origin fork/terminal-memory-controls
```

Open a pull request from that branch to `ChrisZhangJin/nanopi:main` using
[the prepared description](pull-request.md). Push and PR creation are separate
from the local commit; this change does not publish a GitHub release or tag.

For later upstream updates:

```sh
git fetch upstream
git checkout main
git merge --ff-only upstream/main
git checkout fork/terminal-memory-controls
git rebase upstream/main
```

Use a new branch for follow-up work after the PR is merged. Runtime state,
credentials, `target/`, `dist/` and Codestable tool/runtime caches stay ignored.

The stock release build includes local diagnostics and built-in Markdown.
WASM user plugins require a build with `--features wasm`; without it the
existing extension configuration warning remains in effect. Both variants
apply the same `/preview` preference once a plugin is loaded.

```sh
cargo test --locked --all-targets -- --test-threads=1
cargo check --locked --all-targets --features wasm
cargo test --locked --features wasm --test wasm_plugin_integration -- --test-threads=1
cargo build --locked --release --target x86_64-unknown-linux-gnu
```

The GNU artifact needs a compatible glibc Linux host. `make pack` builds the
static musl variant when the musl target and C compiler are installed.
