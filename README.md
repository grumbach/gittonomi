# antforge

**A Git forge that keeps every commit your team ever pushed, encrypted on
[Autonomi](https://autonomi.com).**

antforge is the familiar [Gitea](https://about.gitea.com) for repositories,
issues and pull requests, plus a small sidecar, the *archiver*. The archiver
stores the complete history of every repository on an Autonomi network, and
every repository can be rebuilt from that network alone.

<p align="center">
  <img src="docs/images/hero.png" width="880" alt="The archive view of a repository: archived as version 4 on Autonomi, sealed, and verified in the browser (signed manifest, segments and Git objects checked)">
</p>

> [!WARNING]
> **Experimental: a working proof of concept.**
> antforge shows what a Git forge can do with the Autonomi network underneath. It
> works end to end and it is open source, but it is not a finished product.
>
> - **Not hosted, not supported.** There is no hosted version and no support, and
>   it is not an official Autonomi product. You are free to fork it and run your
>   own copy.
> - **On your machine, with test tokens or your own wallet.** The forge runs on
>   127.0.0.1. `./run.sh --local` stores on a local Autonomi test network on the
>   same machine, paid with test tokens; `./run.sh --mainnet`, an experimental
>   mode, stores on Autonomi's public network instead, paid with real tokens from
>   a wallet of your own ([docs/MAINNET.md](docs/MAINNET.md)). It is not hardened
>   (no TLS).
> - **Nobody else's keys.** The forge never holds, moves or signs tokens with
>   anyone else's keys. Storage is paid only from the wallet of whoever runs the
>   instance.
> - **Your instance, your data.** Anyone can host their own instance by running
>   this code. Whoever runs it owns everything in it: the repositories, the keys and
>   the wallet stay on their machine, and every repository is encrypted before it
>   is stored on the network (unless you publish a public repository's files as a
>   public zip, which anyone can then download).

## Why

A team's Git history is precious and surprisingly fragile. A server dies, an
account is closed, a force-push rewrites `main`. antforge treats the Git server
as a disposable copy, and Autonomi as the record that lasts:

- **Every push is kept.** Each push is archived on Autonomi soon after it is
  accepted (seconds for a small repository on the local network, minutes on the
  public one), including the commits a force-push or a deleted branch leaves
  behind. The archive tab shows when a push is archived.
- **Encrypted before it leaves.** Each repository's history is sealed
  (XChaCha20-Poly1305) before upload, public or private. The network only holds
  encrypted bytes, unless you publish a public repository's files (below).
- **Rebuilt from the network alone.** With the operator's recovery root and
  recovery cards, every repository and release file comes back from Autonomi,
  checked byte for byte.
- **Checked in your browser.** The archive view checks every signature and hash
  itself, and browsers share verified pieces with each other over WebRTC.
- **A one-click public download.** For a public repository, **Publish a zip**
  stores its files as one public zip on Autonomi. Anyone can then download it by
  address, for example at [try.autonomi.com](https://try.autonomi.com/).
- **Still just Git.** You clone, push, review and release as you always have.

The local test network shows how this works rather than protecting you from
losing the machine; the experimental mainnet mode
([docs/MAINNET.md](docs/MAINNET.md)) stores on Autonomi's public network, which
does. Some Gitea
features are off because the archive cannot store them (wikis, Git LFS, Actions,
packages, imports by URL, pull requests from forks, issue attachments). The
[guide's limitations](docs/GUIDE.md#limitations) list them all.

## A quick tour

These screenshots are from a real instance running on a laptop, with a small
demo project.

**Your repository, as usual.** Gitea is unmodified: code, issues, pull requests,
releases. Each repository gets an *Archive* tab, and the top bar links to the
archive.

![A repository in Gitea, with an Archive tab in its tab bar and an Autonomi archive link in the top bar](docs/images/repo.png)

**Push as usual.** The forge checks each push before it accepts it: the archive
must be able to store it, the wallet must be able to pay for it, and it must stay
within your upload limits. The `remote:` line tells you what it costs.

![A terminal: git clone, a commit, and git push, whose output includes "remote: autonomi-forge: archive: paid from alice's sponsored budget"](docs/images/push.png)

**Issues and pull requests.** Reviews, line comments and approvals are Gitea's.
Here Bob force-pushed after a review; his first version is not lost, because the
archive keeps it under *Retained history*.

![The issue list of the demo repository, with labels](docs/images/issues.png)

![A pull request: a review requesting changes with a line comment, the author's reply and force-push, then an approval](docs/images/pull-request.png)

**See where your history lives.** The archive page shows every segment stored on
Autonomi, and what your browser verified itself.

![The archive page: where the archive is stored on Autonomi, its segments, and the checks done in the browser](docs/images/archive.png)

**Choose how history is cut.** Repository admins pick the granularity: how many
segments a version may list before the archiver writes a whole-history
checkpoint. It trades storage per push against downloads per restore. It never
drops history.

![The archive settings: archive granularity presets, Fine (256), Balanced (16) and Coarse (1)](docs/images/settings.png)

**Restore from Autonomi alone.** `prove-restore` moves every local copy of the
history out of reach, rebuilds each repository from Autonomi, and checks every
object, ref and attachment before Gitea serves it again.

![A terminal: scripts/forge.sh prove-restore --yes, ending in RESTORE PROOF PASSED](docs/images/restore.png)

## How it works

<p align="center">
  <img src="docs/images/architecture.svg" width="880" alt="Architecture: git and the browser use Gitea; Gitea's Git hooks call the archiver, which stores sealed segments on Autonomi and can restore every repository from it; the archive UI in the browser verifies what it reads and shares pieces with other browsers over WebRTC">
</p>

- **Gitea is the forge you use.** It is pinned (28.4.0) and unmodified: accounts,
  permissions, issues, pull requests and the web UI are all Gitea's.
- **Git hooks bring in the archiver.** Before Gitea accepts a push, its hook
  measures it and asks the archiver whether it can be stored and paid for. Once it
  is accepted, the archiver fetches it, writes it as signed Git-bundle segments,
  seals them and stores them on Autonomi.
- **The operator pays.** Storage is paid from the operator's own wallet, within a
  budget per account and each account's upload limits (the most one push may
  cost). A push the archive could not store or pay for is refused
  before it is accepted; an accepted push is archived afterwards, and a network or
  payment failure can leave it pending until it is (the archive tab and
  `./run.sh status` say so).
- **Recovery needs only Autonomi.** Each archive has a recovery record on the
  network, sealed under the operator's recovery root. The root and the recovery
  cards (each archive's address on the network) rebuild every repository and
  release file, without the archiver's database.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) has the full picture: data flows, the
storage boundary and the keys.

## Quick start

You need macOS or Linux with Rust (stable) and a C toolchain (the Xcode Command
Line Tools on macOS; a compiler, `make` and `perl` on Linux), Node.js 22.13 or
later, Git 2.39 or later, `curl`, `lsof`, and about 20 GB of free disk. The local
test network also needs [Foundry](https://getfoundry.sh)'s `anvil`. The
[guide](docs/GUIDE.md#requirements) has the details.

```bash
git clone https://github.com/grumbach/antforge.git
cd antforge
./run.sh
```

1. **Run `./run.sh`.** It asks where to keep your history: on a local Autonomi
   test network (free, test tokens), or on Autonomi mainnet (real tokens, from
   your own wallet: it asks for the wallet's secret key once, without showing
   it). `./run.sh --local` and `./run.sh --mainnet` skip the question. The first
   run builds everything, which takes a few minutes. Then your browser opens
   Gitea's *New repository* page, signed in.
2. **Create a repository** there.
3. **Push to it** from your project's folder, with the commands Gitea shows, for
   example:

   ```bash
   git remote add antforge http://127.0.0.1:3300/forge-admin/NAME.git
   git push antforge main
   ```

   No password is asked: `./run.sh` sets Git up to push to this forge. Each push
   is archived on Autonomi a moment later, and the repository's *Archive* tab
   shows it.

Good to know:

- **Upload limits.** A push may cost at most 10 ANT and 0.01 ETH by default
  ([MAINNET.md](docs/MAINNET.md#upload-limits)). Change them on the archive's account
  page; `git push` names that page when it refuses a push.
- **Back up the recovery root, the recovery cards and the signing key** off this
  machine: without them, the encrypted archives cannot be recovered
  ([OPERATIONS.md, Backups](docs/OPERATIONS.md#backups)).
- **The local test network is temporary.** It keeps its data only while it runs.
  After `./run.sh stop` or a reboot, the next `./run.sh` starts a new one and
  archives every repository again.
- **Mainnet runs beside it**, on its own ports (Gitea on 3400, the archive on 3480),
  and pays from the wallet whose key you gave. [docs/MAINNET.md](docs/MAINNET.md)
  says what protects your funds.
- **Formerly Gittonomi.** antforge was renamed in December 2026; links to the old
  repository redirect here, and existing instances, archives and wallet keys keep
  working ([OPERATIONS.md, Upgrades](docs/OPERATIONS.md#upgrades)).

`./run.sh status` shows the health of everything, `./run.sh stop` stops everything
(`./run.sh stop --local` or `--mainnet` only that one), and running `./run.sh` again
opens a new signed-in browser.

## Learn more

| Document | What is in it |
|---|---|
| [docs/GUIDE.md](docs/GUIDE.md) | everything it does, using it with Git, importing from GitHub, limitations |
| [docs/DEMO.md](docs/DEMO.md) | a 15-minute demo, rehearsed by itself on the local test network, then live on mainnet |
| [docs/MAINNET.md](docs/MAINNET.md) | the mainnet mode: your key, what protects your funds, recovering from zero |
| [docs/OPERATIONS.md](docs/OPERATIONS.md) | running an instance: backups, restores, upgrades, troubleshooting |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | components, data flows, archive format, storage boundary, keys |
| [docs/SECURITY.md](docs/SECURITY.md) | the security model, threats and mitigations, reporting a vulnerability |
| [docs/API.md](docs/API.md) | the archiver's HTTP API and the hook protocol |
| [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) | building, testing, the repository's layout, contributing |

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

### Third-party software

Gitea is MIT licensed: `scripts/forge.sh` downloads it from `dl.gitea.com` and
checks it against a pinned SHA-256, and this repository does not redistribute it.
`web/inflate.js` translates Mark Adler's puff.c, under the zlib license (its notice
is at the top of the file).
