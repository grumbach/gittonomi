# Development

antforge is a working proof of concept. It is not a supported product, and there is
no promise that an issue or pull request gets an answer. You are free to fork it and
run your own copy under its license. Changes that make it more correct, safer or
simpler are the most welcome.

## Toolchain

These are the versions the repository was last verified with. Others may work.

| Tool | Verified with | Used for |
|---|---|---|
| Rust (stable) | 1.100.0 | everything in `crates/` |
| Node.js | 24.4.1 (22.13 or later is needed) | `./run.sh`, the restore proof, the JavaScript tests |
| Git | 2.39.5 | the archiver's Git plumbing, the tests |
| Foundry `anvil` | 0.2.0 | the local test network's EVM chain |
| Playwright with Chromium | 1.64.1 (`tests/e2e/package-lock.json`) | the browser parts of the Gitea suites |
| Gitea | 28.4.0, fetched and checked by `scripts/forge.sh` | the forge |

The native libraries need a C toolchain: on macOS the Xcode Command Line Tools
(`xcode-select --install`); on Linux a compiler, `make` and `perl`.

```bash
cargo build --release --locked --workspace --bins
cd tests/e2e && npm ci && npx playwright install chromium && cd -
```

On Linux, Chromium also needs its system libraries:
`cd tests/e2e && npx playwright install-deps chromium` (it asks for root).

## Layout

- `run.sh`: the one entry point for users ([README](../README.md)).
- `crates/forge-core`: the archive model, with no I/O: manifests and their canonical
  JSON, signed envelopes, sealing (`private.rs`), peer tickets, piece hashes, hook
  request signatures.
- `crates/forge-archive`: Git plumbing behind a small `Git` wrapper (cleared
  environment, deadlines, output caps): mirrors, snapshots and fetches, segment
  building, splitting and compaction, restore, inventories, test fixtures.
- `crates/forge-autonomi`: the Autonomi store over `ant-core`, on the local test
  network (guarded to loopback) or on mainnet (with the spend guard), and
  `forge-devnet`, which runs the local network's nodes in one process with Anvil.
- `crates/forge-archiver`: the archiver as a library: the job state machine and its
  database, payments, admission and reservations, granularity, recovery records,
  release attachments, recovery.
- `crates/forge-server`: the binaries:
  - `forge-server archiver` (`archiver_http*`: the HTTP API, the sign-in with Gitea,
    signaling, the worker);
  - `forge-server hook` (`hook.rs`, `admission.rs`: run by Gitea);
  - `forge-cli` (`recover`, `quote`, `wallet`, `fixture`, `inventory`,
    `restore-local`).
- `web/`: the archive pages, plain ES modules built into `forge-server`. Each file is
  listed in `crates/forge-server/src/archiver_http.rs` (add a new one there). Rebuild
  after editing.
- `scripts/`:
  - `forge.sh` (with `lib.sh` and `gitea.lock`): sets up, starts, stops and checks an
    instance, restores it, and runs the Gitea suites;
  - `restore-proof.mjs`: `forge.sh restore` and `prove-restore`;
  - `mainnet-recover.sh`: recovery from mainnet with the recovery root and cards;
  - `demo.sh`: the demo's steps ([DEMO.md](DEMO.md)), and `demo.sh rehearse`;
  - `signin.mjs`, `git-credential.sh`: `./run.sh`'s browser sign-in and Git
    credentials;
  - `testnet-start.sh`, `testnet-stop.sh`, `testnet-health.sh`, `testnet-ctl.sh`: a
    local test network for the Rust devnet tests.
- `config/forge.env.example`: the settings `scripts/forge.sh` reads, for running it
  directly.
- `tests/e2e/gitea/`: the end-to-end suites, each on a fresh instance of its own.
- `tests/scripts/`: tests of `run.sh` and its helpers, with a scratch home and Git
  configuration (nothing is started on a network).

## Tests

| Command | Time | Needs |
|---|---|---|
| `cargo test --workspace` | about 3 minutes | Git |
| `scripts/testnet-start.sh && cargo test -p forge-autonomi -- --ignored --test-threads=1; scripts/testnet-stop.sh` | about 2 minutes | Foundry; the tests against a real local network |
| `node --test web/tests/*.test.mjs` | seconds | Node |
| `node --test tests/scripts/*.test.mjs` | seconds | Node, Git |
| `node tests/e2e/gitea/forge-e2e.mjs` | about 6 minutes | Foundry, the OpenSSH client (`ssh`, `ssh-keygen`), the network once (to fetch Gitea) |
| `node tests/e2e/gitea/archive-e2e.mjs` | about 8 minutes | as above, plus Chromium |
| `node tests/e2e/gitea/webrtc-e2e.mjs` | about a minute | as above, plus Chromium |
| `scripts/demo.sh rehearse` | about 2 minutes | as above; runs `./run.sh --local` in this checkout (none set up yet), so not part of `forge.sh test` |
| `scripts/forge.sh test` | the three suites above | as above |

- **The Gitea suites** each start their own instance in `.local/test-runs/` on free
  ports, so they never touch `.local/forge/`. They stop it at the end, and remove it
  after a passing run. `--keep` or `FORGE_POC_KEEP_TEST_DIRS=1` keeps it.
- **Rust tests** make their directories under `.poc/test-runs/` and remove them once
  they pass; a failing test keeps them and prints where. `FORGE_POC_KEEP_TEST_DIRS=1`
  keeps every one.
- A suite instance kept after a failure is stopped with
  `AF_HOME=<instance> scripts/forge.sh stop --all`, then moved to the Trash by hand.

## Conventions

- **No panics.** The workspace lints (`Cargo.toml`) forbid `unsafe` and deny
  `unwrap`, `expect`, `panic!`, indexing and slicing (`clippy::indexing_slicing`),
  and format strings that do not inline their variables
  (`clippy::uninlined_format_args`). Use `.get()`, pattern matching and `?`. Tests
  return `Result`, or use one local `fail()` helper with an explicit
  `#[allow(clippy::panic)]`.
- **Format strings** inline their variables: `format!("{name}")`.
- **Imports** are `use` declarations at the top of the file, never long inline
  paths.
- **Nothing is deleted.** The scripts move disposable state to the Trash. The
  archiver removes only its own partial downloads (a fetch it killed), keeping the
  latest set, and the public zip it builds once each attempt to store it ends. The
  tests remove only their own directories, once they pass.
- **Every operator-facing error says what happened and what to do.**
- **Formatting and lints** must pass before a change is sent:

  ```bash
  cargo fmt --all
  cargo clippy --all-targets --all-features -- -D warnings
  ```

## Local state

None of these is tracked; Git ignores them all:

- `.local/forge/`, `.local/forge-mainnet/`: the instances `./run.sh` makes;
- `.local/tools/`: the downloaded Gitea;
- `.local/test-runs/`: the Gitea suites' instances;
- `.poc/`: the Rust tests' directories and the test network the devnet tests use;
- `target/`.

`./run.sh --mainnet` also keeps the wallet key in `~/.antforge/` (or in `~/.gittonomi/`
for a [setup from before the rename](MAINNET.md#set-up-before-the-rename)), outside
the checkout.

## Debugging

- **Logs.** `./run.sh` writes the build and start-up output to `.local/run-local.log`
  or `.local/run-mainnet.log`. Each instance logs to its `logs/` folder.
- **More detail:** set `RUST_LOG=debug` before `scripts/forge.sh start`. The default
  is `info`, with the Autonomi client's crates at `warn`. Mainnet ignores it: the
  network and payment libraries do not log there.
- **Test hooks:** `AF_TEST_HOOKS=1 scripts/forge.sh start` (the local network only)
  adds the archiver's cache-eviction endpoint ([API.md](API.md#test-endpoints)). The
  archive page's one test switch, `?stopAfter=N`, closes each WebRTC channel after N
  pieces. Never use either on an instance others use.
- **The hooks** print to the pusher's terminal (`remote: autonomi-forge: ...`). To
  run one by hand, from inside the bare repository Gitea keeps (for example
  `.local/forge/gitea/data/repos/<owner>/<name>.git`), with the instance's paths in
  full:

  ```bash
  F=/path/to/antforge/.local/forge
  echo "<old> <new> refs/heads/main" | GITEA_REPO_ID=1 "$F/bin/forge-server" hook pre-receive --config "$F/hook.json"
  ```

## Contributing

- **Security problems:** report them privately ([SECURITY.md](SECURITY.md)), not in
  an issue.
- **Larger changes:** open an issue first, in particular for the archive format
  (`crates/forge-core/src/manifest.rs`, `private.rs`), the hook protocol and the
  storage boundary. These have compatibility and security consequences
  ([ARCHITECTURE.md](ARCHITECTURE.md)).

To make a change:

1. Keep it focused. Add or update a test that fails without it; for anything that
   touches the archive, Git or Gitea, add an end-to-end check in
   `tests/e2e/gitea/`.
2. Run at least `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D
   warnings`, `cargo test --workspace`, `node --test web/tests/*.test.mjs` and
   `node --test tests/scripts/*.test.mjs`. For
   changes to the archiver, the hooks, `scripts/forge.sh`, `run.sh` or the archive
   pages, also run the relevant Gitea suite.
3. Update the documentation it affects: the [README](../README.md),
   [GUIDE.md](GUIDE.md), [ARCHITECTURE.md](ARCHITECTURE.md),
   [OPERATIONS.md](OPERATIONS.md), [MAINNET.md](MAINNET.md), [API.md](API.md),
   [SECURITY.md](SECURITY.md).

**Commits** follow Conventional Commits: `feat:`, `fix:`, `docs:`, `test:`,
`refactor:`, `build:`, `chore:`, with a scope when it helps (`fix(archiver): ...`).
The body says why, and what was verified. Never commit secrets, anything under
`.local/`, `.poc/` or `target/`, or paths specific to your machine.

**License of contributions.** antforge is licensed under either of the
[Apache License, Version 2.0](../LICENSE-APACHE) or the [MIT license](../LICENSE-MIT),
at your option. Unless you explicitly state otherwise, any contribution
intentionally submitted for inclusion in the work by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without any additional terms
or conditions.
