# Demo

A 15-minute demo of antforge, from a clean clone to a repository rebuilt from
Autonomi alone. Every step has one command or one click, and the same steps run on
two networks:

| | Rehearsal | Live |
|---|---|---|
| Network | a local Autonomi test network on this machine | Autonomi mainnet |
| Cost | free (test tokens) | real ANT and ETH, from your wallet, at the steps marked **PAID** |
| Flag | `--local` (the default) | `--mainnet` |
| Ports | Gitea 3300, archive 3380 | Gitea 3400, archive 3480 |
| try.autonomi.com | not reachable (the zip is downloaded by `scripts/demo.sh download`) | the visitor's download |

Rehearse first. `scripts/demo.sh rehearse` runs the whole demo by itself on the test
network, with three browsers and plain `git`, and prints how long each step took.

## Before the day

On macOS or Linux, with the tools the [guide](GUIDE.md#requirements) lists (Rust,
a C toolchain, Node.js 22.13+, Git 2.39+, `curl`, `lsof`, `unzip`; Foundry's
`anvil` for the rehearsal):

```bash
git clone https://github.com/grumbach/antforge.git && cd antforge
scripts/demo.sh preflight --local     # checks tools, versions, disk, ports, leftovers; changes nothing
scripts/demo.sh setup --rehearsal     # builds (Cargo.lock, --locked) and installs the browser tests' tools
scripts/demo.sh rehearse              # the whole demo by itself, free: ends with DEMO REHEARSAL PASSED
```

Everything is pinned: the Rust crates by `Cargo.lock`, Gitea 28.4.0 by the SHA-256 in
`scripts/gitea.lock` (checked when it is downloaded), Playwright and Chromium by
`tests/e2e/package-lock.json`. The first build takes 5 to 15 minutes; the rehearsal
about 2 more (it prints the time of each step). Add `--try-address ADDRESS` to also
download a zip already published on mainnet through try.autonomi.com (reading only).

For the live demo, also:

- a **new wallet** on Arbitrum One holding only what the demo may spend: what
  `scripts/demo.sh quote --mainnet` gives for the demo's paid steps (two pushes and two
  zips), with a margin, since quotes move by 2 to 3 times within hours (in December
  2026 a push of this repository and one zip of it were each quoted at about 0.2 ANT),
  plus 2 ANT: the forge admits a push only while the wallet holds the push's own
  cautious estimate (shown on its `remote:` line), up to about 0.8 ANT for this
  repository on a new instance; and at least 0.003 ETH for gas (a push is refused
  while the wallet holds less than 0.001 ETH);
- its secret key in a file of yours outside this checkout, holding one line
  `SECRET_KEY=<64 hex characters>`, readable by you alone (`chmod 600`);
- `scripts/demo.sh preflight --mainnet`.

Present from **three separate browser sessions**: the presenter's, a second
account's and an anonymous visitor's. Use three different browsers (for example
Safari, Chrome and Firefox) or three browser profiles. Private windows of one
browser share their sign-in, so they are not separate. Each browser remembers the
archive's signing key of the last instance it saw (trust on first use): before a
new demo, use fresh profiles, or clear the site data of 127.0.0.1 in each of them.

## The demo

Run every command from this checkout, and stay in it: the project the demo pushes
is `.local/demo/project`, reached with `git -C`. On mainnet, add `--mainnet` to every
`scripts/demo.sh` command, and use port 3400 for Gitea and 3480 for the archive.

| # | Do | Expect | Time |
|---|---|---|---|
| 0 | `scripts/demo.sh reset --local --yes` (live: see [Reset](#reset)) | `RESET DONE` | 10 s |
| 1 | `./run.sh --local --no-browser` (live: [Start on mainnet](#start-on-mainnet)), then open the printed link in the presenter's browser | `antforge is running`; the browser on Gitea's *New repository* page, signed in as `forge-admin` | 1 to 3 min (the first start downloads Gitea and sets up) |
| 2 | Create a repository named `antforge`, **public** (leave *Make repository private* unticked), nothing else | Gitea's empty-repository page with push instructions | 20 s |
| 3 | `scripts/demo.sh project` | `Ready: .../.local/demo/project`: a clone of this checkout | 5 s |
| 4 | Live only: `scripts/demo.sh quote --mainnet` | live quotes for each paid step and their total, the upload limits, the wallet's balance; `QUOTE ONLY: nothing was paid` | 1 to 3 min |
| 5 | **PAID** on mainnet. `git -C .local/demo/project remote add antforge http://127.0.0.1:3300/forge-admin/antforge.git`, then `git -C .local/demo/project push antforge main --tags` | no password asked; a `remote: autonomi-forge: ...` line with the estimate and who pays | 10 s (mainnet: 1 to 3 min) |
| 6 | In Gitea, the repository's **Archive** tab opens the archive page. There: **Sign in** (top right), **Sign in with the forge**, Gitea's **Authorize Application**, then the page's own **Archive** tab (next to Code and Commits) | a green `verified archive v1` badge; Storage shows where each sealed segment lives on Autonomi, and a *Public download* panel | 30 s |
| 7 | **PAID** on mainnet (one upload). Under *Public download*, tick **Publish a new zip automatically after every push, tag or release** (it also publishes the current version) | a spinner (*Storing the zip of v1 on Autonomi*), then *Zip of v1* with its address; on mainnet a **try.autonomi.com** link | 10 s (mainnet: 1 to 3 min) |
| 8 | **PAID** on mainnet (a push and a zip; quote again first). Change a file in `.local/demo/project`, then `git -C .local/demo/project commit -am "a change"`, `git -C .local/demo/project tag -a demo-1 -m "Demo release"`, `git -C .local/demo/project push antforge main --tags` | the push's `remote:` line; the page moves to v2 and, with no click, shows *Zip of v2* | 30 s (mainnet: 2 to 5 min) |
| 9 | The visitor, in the third browser. Live: open the **try.autonomi.com** link (or `https://try.autonomi.com/#ADDRESS`). Rehearsal: `scripts/demo.sh download ADDRESS --compare .local/demo/project` | live: the page fetches the chunks and offers `autonomi-<address>.zip`, which unzips to the repository's files; rehearsal: `IDENTICAL: the zip holds exactly the N files of <commit>` | 30 s to 1 min |
| 10 | WebRTC. `scripts/demo.sh user bob` and open its link in the second browser; there, open `http://127.0.0.1:3380/#/forge-admin/antforge/archive` (the Archive tab) and sign in the same way. Keep the presenter's archive page open meanwhile | Bob's page: `verified archive v2`; its transfer line shows **WebRTC from peers: N pieces** (from the presenter's browser) and **Archiver over HTTP: 0** | 1 min |
| 11 | The fallback. Close the presenter's and Bob's pages; run `scripts/demo.sh user bob` again and open the new link in the second browser (sign in there again if asked), then the same `.../#/forge-admin/antforge/archive` page | **WebRTC from peers: 0**, **Archiver over HTTP: N pieces**: with no browser to share, the archiver serves them (from its cache, or from Autonomi) | 1 min |
| 12 | Losing the server. `scripts/demo.sh restore --local --compare .local/demo/project` and type `DELETE` | the backup (recovery root and cards) copied to `~/.antforge/demo-backups`; the forge stopped and its repositories, database and caches moved to the Trash; `RECOVERY DONE`; then `same main ...`, `same demo-1 ...` and `RESTORED: every branch and tag of .../project came back from Autonomi` | 1 min (mainnet: 2 to 5 min, free: reading only) |
| 13 | `scripts/demo.sh reset --local --yes --browser` (live: [Reset](#reset)) | `RESET DONE`: stopped, moved to the Trash, this checkout's Git helper removed | 20 s |

### Start on mainnet

Step 1 on mainnet gives `./run.sh` your key once, from your file, without it reaching
the command line or your shell's history:

```bash
(set +xv; set -a; . /path/to/your/secret_key.env; ./run.sh --mainnet --no-browser)
```

It prints the wallet's address and balance, keeps the key in
`~/.antforge/mainnet-wallet.key` (mode 600) and starts the forge on ports 3400 and
3480. From then on, `./run.sh --mainnet --no-browser` alone restarts it. A machine set
up before the project was renamed keeps using `~/.gittonomi` instead, for the key and
the backups below ([MAINNET.md](MAINNET.md#set-up-before-the-rename)).

Before each step marked **PAID**, `scripts/demo.sh quote --mainnet` shows what it will
cost now. The upload limits in force are on the archive's account page
(`http://127.0.0.1:3480/#/account`; 10 ANT and 0.01 ETH per push by default): a push
estimated above them is refused before anything is paid. A public zip is not a push: no upload limit applies to it, so
the owner's budget and the wallet bound it. The wallet's balance bounds everything.

### Reset

| | Command | What it moves to the Trash |
|---|---|---|
| Rehearsal | `scripts/demo.sh reset --local --yes --browser` | the local instance (`.local/forge`) and `.local/demo`; removes the Git credential helper this checkout set for port 3300; clears the default browser's data for 127.0.0.1:3300 and :3380 |
| Live, keep the wallet | `scripts/demo.sh reset --mainnet --browser`, then type `DELETE` | the mainnet instance (`.local/forge-mainnet`, with its recovery root) and `.local/demo`; the kept key stays in `~/.antforge` |
| Live, from zero | `scripts/demo.sh reset --mainnet --forget-key --browser`, then type `DELETE` | the same, and the kept key file (unread, to the system Trash): the next start asks for a key again |

On mainnet, reset always asks for `DELETE` to be typed, `--yes` or not.

Nothing is deleted: it all stays in the Trash until you empty it. The backups step 12
made stay in `~/.antforge/demo-backups`: each holds a recovery root, so keep them
private, or move them to the Trash yourself once they are no longer needed. `--browser`
clears the default browser only: close the other browsers' sessions too. What was
stored on mainnet stays there: the sealed archives (unreadable without the recovery
root) and the public zips (readable by anyone with their address).

## Presenter checklist

Before:
- [ ] `scripts/demo.sh rehearse` passed on this machine today (about 2 minutes).
- [ ] `scripts/demo.sh preflight --mainnet` (live) or `--local`: `PREFLIGHT OK`.
- [ ] Live: the wallet holds what `scripts/demo.sh quote --mainnet` gives for the whole demo, plus 2 ANT, and at least 0.003 ETH.
- [ ] `scripts/demo.sh reset ... --browser` done; no other program on the ports.
- [ ] Three separate browsers (or profiles) ready, fresh or with 127.0.0.1's site data cleared; the terminal's font large; notifications off.
- [ ] Network: mainnet steps need a stable connection (writes take minutes).

During:
- [ ] Say **PAID** before steps 5, 7 and 8 on mainnet; quote again before step 8.
- [ ] Keep the presenter's archive page open through step 10.
- [ ] Copy the zip's address from the Archive tab (the copy button next to it).

After:
- [ ] Live: keep the backup step 12 made (`~/.antforge/demo-backups/backup-*`) if the
  archives should stay recoverable; it is the only copy of their recovery root once the
  instance is reset.
- [ ] `scripts/demo.sh reset ...` for the next run.

## If something goes wrong

On mainnet, read `--mainnet` for `--local` in every command below.

| Symptom | Do |
|---|---|
| `PREFLIGHT` lists `FIX` lines | do what each says, then run it again |
| A port is taken | `./run.sh status --local`, then `./run.sh stop --local` (plain `./run.sh stop` stops both networks); or stop the program `preflight` names |
| The sign-in link says it expired or was used | `./run.sh --local --no-browser` prints a new one (`scripts/demo.sh user bob --local` for Bob's) |
| The archive page: *archive key changed since first use (TOFU pin)* | that browser remembers an earlier instance's key: clear the site data of 127.0.0.1 in that browser (or profile), or use a fresh profile, then reload |
| `git push` asks for a password | the push URL must be `http://127.0.0.1:3300/...` exactly (3400 on mainnet); `./run.sh --local --no-browser` sets Git's helper again |
| `git push` is refused over the upload limits | the estimate is above the account's limits: raise them on the archive's account page, or push less |
| `git push` says *the archiver is paying for another write* | a payment is under way: push again in a minute |
| `git push` says *spending is halted* | see `SPENDING HALTED` below; funding the wallet does not lift it |
| `git push` says *the forge's wallet cannot pay for this push* | the wallet holds less than the push's cautious estimate (the message gives both): `./run.sh stop --mainnet`, fund the wallet (never while the archiver runs: see [MAINNET.md](MAINNET.md#if-spending-halts)), `./run.sh --mainnet --no-browser`, then push again |
| The archive page says *not archived yet* for long | `./run.sh status --local`; on mainnet a first write can take minutes |
| No zip; the panel says why (*No zip of vN: ...*) | archived while the repository was not public: make it public, push a new version, and tick the automatic switch again (seeing the repository private turned it off). Over the size limit: that version is never published; a new version with fewer or smaller files can be. The default branch moved on: the next version is published |
| The zip spinner stays | `./run.sh status --local` (`public_zips_failing`), and the archiver's log (`.local/forge*/logs/archiver.log`); it is retried |
| Bob's page shows `WebRTC from peers: 0` in step 10 | the presenter's archive page must be open and signed in, in another browser; reload Bob's page |
| `restore` says the forge is not running, or the archive is still catching up | it removes nothing until the running archiver says every push is on Autonomi: start the forge if needed, wait until the archive page shows the last push archived, then run it again |
| `restore` ends with `DIFFERS` or *did not come back* | nothing is lost: it prints where in the Trash the server's copies went; move them back as it says and start the forge again |
| `restore` stops after moving the server's copies (the network did not answer) | the backup is kept: run the `scripts/mainnet-recover.sh --kit ...` command it printed once the network answers (each run writes to a new folder), or put the server back as it says |
| `SPENDING HALTED` (mainnet) | [MAINNET.md, If spending halts](MAINNET.md#if-spending-halts): check the wallet's transactions, `./run.sh stop --mainnet`, move the marker to the Trash, `./run.sh --mainnet` (`./run.sh status` says when a payment is merely under way) |

## Narration (optional)

1. *"This is antforge: ordinary Gitea, plus an archiver that keeps every push on
   Autonomi. One command starts it."*
2. *"A repository, created the usual way."*
3. *"And pushed with plain git. No password: the push tells us what archiving it
   costs and who pays."* (Live: *"This push is paid in ANT on Autonomi's public
   network, and the forge refuses anything above our limits before paying."*)
4. *"The archive page: that push is now sealed on Autonomi, and this browser has
   checked every signature and hash itself."*
5. *"One tick makes the repository downloadable by anyone: each push now also
   stores a public zip of the files."*
6. *"A visitor needs nothing but the address."* (Live: *"try.autonomi.com fetches it
   straight from the network."*)
7. *"Browsers share what they verified: Bob's browser got the archive from mine, over
   WebRTC, and checked it. With nobody to share, the archiver serves it."*
8. *"Now the server is lost: its repositories, its database, everything. From two
   small backup files, Autonomi gives every branch and tag back, byte for byte."*
