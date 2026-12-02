# Gittonomi guide

The details behind the [README](../README.md): what the forge does, running an
instance, using it with Git, importing a repository, and the limitations. Running an
instance day to day (backups, restores, upgrades, troubleshooting) is in
[OPERATIONS.md](OPERATIONS.md); the mainnet mode is in [MAINNET.md](MAINNET.md).

- [What works](#what-works)
- [Requirements](#requirements)
- [Running an instance](#running-an-instance)
- [Using it with Git](#using-it-with-git)
- [Importing a repository](#importing-a-repository)
- [Limitations](#limitations)

## What works

Each item below is exercised end to end by the test suites against the real Gitea,
the real archiver and a real local Autonomi network ([DEVELOPMENT.md](DEVELOPMENT.md)).

- **Accounts and access** (Gitea):
  - accounts, sessions, organizations and teams, collaborators with read or write
    access;
  - public and private repositories: anonymous users cannot see private ones;
  - account recovery with Gitea's own commands (a new admin, a password reset).
- **Git over HTTP and SSH** (Gitea's built-in SSH server):
  - clone, fetch and push of branches, lightweight and annotated tags, and notes;
  - force-push: the rewound commits stay in the archive;
  - pull-request heads (`refs/pull/*`) are archived too, with the repository's next
    push or within the hour, so opening pull requests costs the owner almost nothing;
  - forks are archived as their owners' repositories, paid from their budgets.
- **Collaboration** (Gitea): browsing, history, compare and diffs; issues with
  comments, labels, assignees and milestones; pull requests from branches of the same
  repository, with line comments, reviews, approvals, merge, close and reopen;
  releases with attachments; repository, user, issue and code search.
- **Complete history on Autonomi** (the archiver):
  - every push is measured before it is accepted, and archived soon after (seconds
    for a small repository on the local network, minutes on mainnet). A network or
    payment failure leaves it pending until it is, and the Archive tab and
    `./run.sh status` say so;
  - a push the archive could not store, or its owner could not pay for, is refused,
    and so is every push while the archiver is unreachable;
  - nothing a push drops (force-push, deletion, moved tag) is lost: the
    `reference-transaction` hook keeps it under `refs/retained/<oid>`, and the
    archive stores it. The Archive tab's *Retained history* panel lists these tips.
- **Encryption before storage.** Every archive, public or private, is sealed
  (XChaCha20-Poly1305 with a random key per archive) before it reaches Autonomi, so
  changing a repository's visibility never exposes its history. Every read checks
  the stored hash, the AEAD tag, the plaintext hash, the manifest signature and
  `git bundle verify`.
- **Recovery from Autonomi alone.** Each archive has a recovery record on the
  network, sealed under the operator's **recovery root**. The root plus the recovery
  cards (which hold no key) rebuild every repository and release attachment without
  the archiver's database.
  - `scripts/forge.sh prove-restore --yes` proves it on the local network: it
    recovers each repository once from Autonomi (a rehearsal: nothing moves if the
    network cannot serve it), moves every local copy of the history to the Trash,
    rebuilds everything from Autonomi alone, and checks every ref, HEAD, the retained
    commits, the objects, `git fsck` and each attachment's SHA-256 before Gitea
    serves it again.
  - On mainnet, `scripts/mainnet-recover.sh` does it from the backed-up root and
    cards ([MAINNET.md](MAINNET.md#recover-from-zero)).
- **A public download of a public repository.** On the Archive tab, someone who can
  push presses **Publish a zip**: the files of the archived default branch become one
  public zip on Autonomi, shown with its address. Anyone downloads it by that address:
  on mainnet, in a browser at `https://try.autonomi.com/#ADDRESS` (the page links
  it), or with `ant file download ADDRESS -o NAME.zip`; on the local test network,
  with `target/release/forge-cli download --address ADDRESS --out NAME.zip
  --devnet-state-dir .local/forge/autonomi`. It is one upload, paid like a push, and
  only when asked. A version is stored once. A repository admin can tick **Publish a
  new zip automatically after every push, tag or release**: the newest archived
  version then gets its zip with no click after each push (one paid upload each;
  pushes close together share one). Only a version archived while the repository was
  public is published, and only while it still is; making the repository private
  turns the automatic zips off (the archiver looks every 30 s or so). A zip holds
  only the commit that anyone, signed in or not, sees as the default branch when it is
  uploaded. What was published stays public for good. When a zip will not be
  published (too large, a version archived while private, the branch moved on), the
  Archive tab says why. A version archived before this forge recorded visibility (an
  instance set up with an older Gittonomi) cannot be published: push once more.
- **Granularity.** Per repository, the most segments one archived version may list
  before a checkpoint (a bundle of the whole history) is written: 1 to 256, default
  256. Repository admins change it on the archive's *Settings* tab. It trades storage
  per push against downloads per restore, and never drops history.
- **Peer-to-peer transfer.** Two signed-in browsers exchange verified archive pieces
  over WebRTC. An interrupted transfer resumes with exactly the missing pieces; with
  no peer, the archiver serves from Autonomi. A private archive is shared only
  between users who can read it.
- **Sign-in to the archive UI with Gitea** (OAuth2 with PKCE). The archiver never
  sees a password.
- **Operations.** One command each to start, stop and check the forge, restore it,
  and run the test suites. `/api/health` reports counts, lags and problems. Hook
  requests are signed with a timestamp and a single-use nonce.

## Requirements

- macOS (arm64 or x86-64) or Linux (x86-64 or arm64). Verified on macOS 15 (arm64).
- Rust stable (verified with 1.100), and a C toolchain for the bundled native
  libraries: on macOS the Xcode Command Line Tools (`xcode-select --install`); on
  Linux a compiler, `make` and `perl` (for example `build-essential` and `perl` on
  Debian or Ubuntu).
- Node.js 22.13 or later (`node:sqlite` without a flag; verified with 24.4).
- Git 2.39 or later: the archive's `reference-transaction` hook needs it. Also
  `curl`, `lsof` (the restore proof checks with it that nothing holds the files it
  moves), and `ssh` for SSH pushes.
- For the local test network, [Foundry](https://getfoundry.sh)'s `anvil`, the local
  chain the test network pays with. `./run.sh --local` refuses to run without it.
- About 20 GB of free disk for a first release build plus the test runs.

The first run downloads Gitea 28.4.0 for your platform from `dl.gitea.com`, and
refuses it unless it matches the SHA-256 pinned in
[`scripts/gitea.lock`](../scripts/gitea.lock). Running the test suites needs
Playwright too ([DEVELOPMENT.md](DEVELOPMENT.md)).

## Running an instance

```bash
./run.sh --local      # local Autonomi test network, Gitea and the archiver; opens your browser, signed in
./run.sh --mainnet    # the same on Autonomi mainnet, paid from your wallet (MAINNET.md)
./run.sh status       # health of everything
./run.sh stop         # stop everything; stop --local or stop --mainnet: only that one
```

With neither `--local` nor `--mainnet`, `./run.sh` asks which. The first run builds
everything and sets the instance up in `.local/forge` (`.local/forge-mainnet` on
mainnet). Each run then:

- opens Gitea's *New repository* page in your browser, signed in as the admin,
  `forge-admin`, through a one-time link (`--no-browser` prints the link instead);
- sets Git up to push to the forge with no password: a credential helper for the
  forge's address, in your global Git config, that answers with a push token of the
  admin's.

Underneath, `./run.sh` runs `scripts/forge.sh`, the operator's tool
([OPERATIONS.md](OPERATIONS.md)).

- **Gitea:** <http://127.0.0.1:3300> (3400 on mainnet). To sign in from another
  browser, run `./run.sh` again, or use `forge-admin` with the password in
  `.local/forge/secrets/admin-password`. If you change that password in Gitea, write
  the new one into that file too ([OPERATIONS.md](OPERATIONS.md#accounts)). Create
  accounts in *Site Administration*: registration is closed by default.
- **Archive UI:** <http://127.0.0.1:3380> (3480 on mainnet). It is linked from
  Gitea's navbar and from an **Archive** tab on every repository. Sign in with your
  Gitea account.

Everything listens on 127.0.0.1. Gitea's SSH server is on port 3322 (3422 on
mainnet). [`config/forge.env.example`](../config/forge.env.example) lists the
settings `scripts/forge.sh` reads at setup.

**Back up the recovery root, the recovery cards and the signing key** somewhere
other than this machine: without them, the encrypted archives cannot be recovered
([OPERATIONS.md, Backups](OPERATIONS.md#backups)).

## Using it with Git

```bash
# HTTP (your Gitea password, or a personal access token)
git clone http://127.0.0.1:3300/alice/project.git
git push origin main

# SSH (add your public key in Gitea: Settings -> SSH / GPG Keys)
git clone ssh://git@127.0.0.1:3322/alice/project.git
```

On the machine that ran `./run.sh`, Git answers for the forge's address with the
admin's push token (the credential helper above), so HTTP pushes from there go in as
`forge-admin`. To push as another account from that machine, use SSH, or remove the
helper ([OPERATIONS.md, Accounts](OPERATIONS.md#accounts)).

Each push prints what the archive does with it. The owner of the repository sees,
for example:

```
remote: autonomi-forge: archive: paid from alice's sponsored budget (this push estimated at 0.13 ANT; about 9.76 ANT left after it, settled once it is archived)
```

Collaborators see the same line without the amounts, and so does everyone for an
organization's repositories: the admins of its repositories see its budget on the
archive's *Settings* tab. The estimate is a reservation, released as each push
settles. When pushes still being archived hold the whole budget, the next push waits
for them (up to a minute), then is refused with "try again in a minute".

The admin's own pushes have no budget limit (the wallet pays), so the admin sees
`paid from the archiver's wallet for forge-admin (this push estimated at 0.13 ANT)`.

**Upload limits.** A push estimated to cost more than its owner's upload limits
([MAINNET.md](MAINNET.md#upload-limits)) is refused before Git accepts it, and the
owner is told the estimate, the limit and where to change it:

```
remote: autonomi-forge: refusing the push: the archive refused it: this push is estimated at 12.5 ANT in tokens, over your upload limit of 10 ANT per push. Raise the limit on the archive's account page, http://127.0.0.1:3380/#/account, then push again; or push in smaller parts (or later, if prices on the network are high right now)
```

Change them on the archive's account page (your avatar in the archive UI), or go back
to the defaults there. A collaborator pushing over the owner's limits is told to ask
the owner.

The archive's hooks also refuse, with the reason:

- pushes to `refs/for/*` (Gitea's AGit flow), `refs/pull/*`, `refs/retained/*` or
  refs outside branches, tags and notes, and so `git push --mirror` (see
  [Importing a repository](#importing-a-repository));
- tags of trees or blobs;
- every push while the archiver is unreachable, and a push it did not answer in time
  (it is up but busy: try again in a minute).

Gitea refuses wiki and Git LFS pushes itself: both are disabled, because the archive
does not store them.

## Importing a repository

Gitea's *New Migration* (an import from a URL) is disabled: an import is a push,
measured and paid for like any other.

1. **Create an empty repository** in Gitea.
2. **Push branches, tags and notes,** from a clone or from a `git clone --mirror`:

   ```bash
   git push <forge-url> 'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*' 'refs/notes/*:refs/notes/*'
   ```

   A mirror clone has every branch; an ordinary clone pushes its local ones.
   `git push --mirror` is refused as a whole: a mirror of GitHub or another forge
   carries `refs/pull/*`, and on a re-sync it would delete the forge's
   `refs/retained/*`.
3. **Re-sync** later from the same clone, after `git fetch --prune` from the source:

   ```bash
   git push --force --prune <forge-url> 'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*'
   ```

   What a force-push drops is kept under `refs/retained/*`, as for any push.

**GitHub's pull-request history.** Commits only `refs/pull/*` reaches are not imported
by the above. To keep them, push the pull requests' heads as branches:
`git push <forge-url> 'refs/pull/*/head:refs/heads/github-pr/*'`. Add that refspec
to every re-sync too, or `--prune` deletes those branches (their commits then stay
only under `refs/retained/*`).

**Releases** are not imported: recreate them with Gitea's API once the tags are
pushed. For example, with `jq`:

```bash
GH=OWNER/REPO                                     # the GitHub repository
API=http://127.0.0.1:3300/api/v1/repos/alice/project
TOKEN=...                                         # a Gitea token with write:repository
curl -fsSL "https://api.github.com/repos/$GH/releases?per_page=100" |
  jq -c 'reverse | .[]' | while read -r rel; do   # oldest first
  id=$(printf '%s' "$rel" | jq '{tag_name, name, body, prerelease, draft}' |
    curl -fsS -H "Authorization: token $TOKEN" -H 'content-type: application/json' \
      --data-binary @- "$API/releases" | jq -r .id)
  printf '%s' "$rel" | jq -r '.assets[] | [.name, .browser_download_url] | @tsv' |
    while IFS=$'\t' read -r name url; do
      curl -fsSL -o "$name" "$url"
      curl -fsS -H "Authorization: token $TOKEN" -F "attachment=@$name" \
        "$API/releases/$id/assets?name=$name" > /dev/null
    done
done
```

Release dates become the import date. Each attachment is stored sealed on Autonomi
and paid by its size; the archiver stores a few per 30-second pass, so many take
several minutes (the Archive tab's storage panel shows them). Pushing and releases
need a Gitea token with `write:repository`; creating a repository through the API
needs `write:user`.

## Limitations

- **A working proof of concept on your machine.** It runs on loopback over plain HTTP (no
  TLS), on a local test network paid with test tokens (`./run.sh --local`), or, in
  an experimental mode, on Autonomi mainnet, paid from a wallet of your own
  (`./run.sh --mainnet`; [MAINNET.md](MAINNET.md) says what protects the funds).
- **The local network lasts as long as its processes.** It keeps its data only while
  it runs: `./run.sh stop`, a reboot, or a crash of the `forge-devnet` process (all
  its nodes run in it) ends it. The next `./run.sh --local` starts a new, empty
  network and archives every repository again from Gitea. Durability across restarts
  needs a persistent network: the mainnet mode.
- **Durability lag.** A push is durable on Autonomi once it is archived: seconds
  after it is accepted for a small repository on the local network, more for a large
  history or many repositories (the archiver works through them one at a time). Until
  then it exists only in Gitea. The archive UI and `/api/health` show the lag.
- **Limits per repository** (refused in words when reached):
  - its history: 128 MiB;
  - per push: files of at most 32 MiB, 500,000 objects at most;
  - SHA-1 repositories only;
  - 10,000 refs (branches, tags, notes and pull-request heads), of which at most
    5,000 pull-request heads;
  - release attachments: 64 MiB each, 10,000 per repository.
- **Pull requests come from the same repository.** One from a fork would bring the
  fork's commits in without a push the archive measured, paid from the base owner's
  budget: Gitea's comparison page says so and hides its *New Pull Request* control
  there. A contributor needs write access to push a branch (branch protection keeps
  the default branch safe), or sends a patch (`git format-patch`, then `git am`).
- **Forks take their parent's visibility in Gitea.** Making a private repository
  public makes its private forks public too. The repository's settings page warns
  when it has forks.
- **Outside a push, Gitea names only what the repository holds.** A tag or branch
  made in Gitea's pages or API must point at a commit already in the repository; an
  annotated tag made there is refused (push annotated tags), and so is Gitea's *Sync
  fork* button (pull and push instead).
- **A branch renamed in Gitea's pages to a name the archive cannot store** (not
  ASCII) stops that repository's archiving, and its pushes are refused, saying how to
  undo it. Renamed again to an ordinary name, archiving resumes.
- **Some changes reach the archive within 30 seconds, not at once:** repository
  deletions and forks, release attachments, and branches or tags created or deleted
  in Gitea's pages or API. The archiver's reconciler picks them up. An attachment
  deleted within that window, or a repository deleted within the durability lag, may
  never reach the archive.
- **What Autonomi holds is Git.** Losing Gitea's database as well rebuilds the
  repositories and release attachments, not issues, pull-request discussions,
  accounts or permissions: back them up with `scripts/forge.sh gitea dump`
  ([OPERATIONS.md, Backups](OPERATIONS.md#backups)).
- **Disabled because they are not archived:** wikis, Git LFS, packages, Actions,
  issue and comment attachments, pull and push mirrors, and imports by URL. The AGit
  flow (`refs/for/*`) is disabled too.
- **No key rotation.** The archive signing key and the recovery root are not
  rotated. What to do if one leaks is in
  [OPERATIONS.md](OPERATIONS.md#the-archivers-signing-key-is-lost).
- **Recovery restores the head version.** The head holds every object of every
  earlier version, and an earlier version's refs are in its manifest
  (`GET /api/repos/{owner}/{repo}/manifest?version=N`), but the tools do not restore
  an earlier version of a sealed archive.
- **The browser trusts its server.** The archive UI's checks run in JavaScript the
  archiver serves. Without the archiver, the operator rebuilds a repository with
  `forge-cli recover` and the recovery root.
- **Upstream advisories.** The Autonomi client stack has open dependency advisories
  with no local fix; see [SECURITY.md](SECURITY.md).

The security model, and what the archiver and the network each hold, are in
[SECURITY.md](SECURITY.md) and [ARCHITECTURE.md](ARCHITECTURE.md).
