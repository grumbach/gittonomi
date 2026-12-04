# Operations

Running an instance: its commands, layout, health, accounts, backups, restores,
upgrades and troubleshooting. Every command runs from the repository root. The
instance lives in `AF_HOME`: `.local/forge` by default, `.local/forge-mainnet` for
the one `./run.sh --mainnet` runs.

## Commands

`./run.sh` is the usual way to start and stop. It runs `scripts/forge.sh` for the
local instance (`--local`) or the mainnet one (`--mainnet`), and adds what a person
needs: the browser signed in, Git set up to push, the admin's budget with no limit.
The commands below are the operator's, for everything else. To run them on the
mainnet instance, set `AF_HOME=.local/forge-mainnet`.

| Command | Does |
|---|---|
| `./run.sh [--local \| --mainnet] [--no-browser]` | sets up (the first time), starts, and opens Gitea's *New repository* page signed in; asks which network if neither is given; on mainnet, asks for the wallet's secret key once ([MAINNET.md](MAINNET.md)) |
| `./run.sh stop [--local \| --mainnet]` | stops every instance set up here, or only the one named; stopping the local one ends its test network and its data |
| `./run.sh status [--local \| --mainnet]` | the health of every instance set up here, or of the one named; non-zero when anything is down or degraded |
| `scripts/forge.sh setup` | fetches and checks Gitea, builds, writes the configuration and secrets, creates the database, the bootstrap admin and the archiver's service account |
| `scripts/forge.sh start [--new-network \| --new-network-if-needed]` | starts the local Autonomi network, Gitea and the archiver (setup first if needed), then prints the addresses. A local network does not survive a full stop: `start` refuses to start a new, empty one under existing archives unless given `--new-network`, which archives every repository again from Gitea; `--new-network-if-needed` (what `./run.sh --local` uses) does that only when the old one has stopped |
| `scripts/forge.sh stop [--all]` | stops the archiver and Gitea; with `--all`, the local network too, which ends its data |
| `scripts/forge.sh status` | health of Gitea, the archiver (with its `/api/health` summary) and the local network; its exit code is non-zero when anything is down or degraded |
| `scripts/forge.sh env` | addresses, and where the admin's password is |
| `scripts/forge.sh gitea ARGS` | the instance's Gitea command line, with its `app.ini` and work path: for example `gitea dump` or `gitea admin user change-password` |
| `scripts/forge.sh install-hooks` | reinstalls the archive hooks in every repository (after Gitea regenerates its hooks, or a repository copied in by hand) |
| `scripts/forge.sh restore` | rebuilds every repository and release attachment Gitea is missing from Autonomi (instance stopped; local network only) |
| `scripts/forge.sh prove-restore --yes` | the destructive proof: moves every local copy of the history to the Trash, rebuilds it from Autonomi, verifies it (local network only) |
| `scripts/forge.sh reset --yes` | stops everything, moves the whole instance to the Trash, sets up a new one (local network only) |
| `scripts/forge.sh test` | the three Gitea suites, each on a fresh instance of its own; one suite alone: `node tests/e2e/gitea/<suite>.mjs` ([DEVELOPMENT.md](DEVELOPMENT.md)) |

On mainnet, `restore`, `prove-restore`, `reset` and `start --new-network` are
refused: every repository comes back from the backed-up root and cards with
`scripts/mainnet-recover.sh` ([MAINNET.md](MAINNET.md#recover-from-zero)).

The scripts delete nothing of an instance: `reset` and `prove-restore` move files to
the Trash (`~/.Trash`, or `.local/trash` where there is none).

## Layout

```
.local/forge/
  forge.env                 ports, instance id, Gitea version (written by setup, updated by start)
  gitea-hooks-version       the Gitea version the repositories' hooks were written for
  bin/                      the forge-server and forge-cli binaries the hooks and tools run
  hook.json                 the hooks' configuration
  run/                      pid files of Gitea and the archiver, with their identities;
                            ./run.sh's signin.html (the one-time sign-in link) and budget.json
  secrets/                  admin-password, push-token, service-token, hook-secret,
                            oauth-client.json, operator-token (0600)
  gitea/
    custom/conf/app.ini     Gitea's configuration, with its own secrets (0600)
    custom/templates/       the archive link in the navbar, the Archive tab, two warnings
    git-template/hooks/     the hooks every new repository gets
    data/gitea.db           Gitea's database: accounts, issues, pull requests, releases
    data/repos/             Gitea's Git repositories (rebuilt from Autonomi if lost)
    data/attachments/       release attachments (rebuilt from Autonomi if lost)
    log/                    Gitea's logs
  archiver/
    archive.db              archive state, per-archive keys, payments
    archive-key.hex         the archive signing key (Ed25519)
    recovery-root.key       the recovery root: BACK IT UP
    recovery/*.json         recovery cards (no key in them, but they name the repositories):
                            back them up with the root
    spending-halted         on mainnet, while spending is halted (MAINNET.md)
    debug-token             with AF_TEST_HOOKS=1 only: the test endpoint's token
    mirrors/ views/ cache/ manifest-cache/ evicted/
                            disposable copies
    pending/                segments built and not yet stored
    quarantine/             cache files that failed their hash check (moved, never deleted)
  autonomi/                 the local network's nodes and chain (local instance only)
  logs/                     archiver.log, gitea.out, setup.log
  proofs/                   reports of prove-restore and restore runs
  restore-staging/          repositories being rebuilt, before they are checked and moved into place
```

The archiver pays for every write with its own wallet, the operator's: the local
network's funded test key, or on mainnet the operator's key file outside the
instance ([MAINNET.md](MAINNET.md)). It holds no one else's key.

## Health

`scripts/forge.sh status` (or `./run.sh status`) shows each service, and
`curl http://127.0.0.1:3380/api/health` returns the archiver's summary. It holds
counts only, never repository names:

- **Archives:** totals, active, frozen, tombstoned (repository deleted), sealed, with
  an error, archiving.
- **`oldest_unarchived_push_secs`:** the durability lag.
- **`pointer_lag_secs`:** how far recovery lags the archive.
- **`pointers_pending`:** how many archives' recovery Pointers are not yet at their head (0: recovery sees every stored version).
- **`release_attachments`:** how many are stored.
- **`status`:** `ok`, or `degraded` with `problems`: an archive with an error or
  frozen, a push waiting over 10 minutes, a recovery Pointer over 10 minutes behind,
  release attachments not stored or not yet listed for recovery, public zips whose
  upload keeps failing for a minute (`public_zips_failing`), a spending halt (mainnet:
  every paid write waits for the operator), or a worker pass running for 30 minutes.
  Each problem names its reason.

Per repository, the archive UI shows its state, versions, lags and the last error,
and so does `GET /api/repos/{owner}/{repo}` ([API.md](API.md)). Gitea shows an
"archived on Autonomi in manifest vN" commit status (`autonomi-archive`) on each
archived branch tip, linking to the repository's page in the archive UI.

Logs: `.local/forge/logs/archiver.log` (set `RUST_LOG` for more on the local network;
on mainnet the filter is fixed), `.local/forge/gitea/log/`, and the local network's
`.local/forge/autonomi/logs/devnet.log`.

## Accounts

- **Bootstrap admin.** `forge-admin`, with a random password in
  `secrets/admin-password`. Gitea does not force a change. If you change it in Gitea
  (avatar menu -> *Settings* -> *Account*), write the new password into
  `secrets/admin-password` too (one line, 0600): `./run.sh` signs your browser in
  with it, and `start` uses it to register the archive UI's sign-in while
  `secrets/oauth-client.json` is missing. Both say so when Gitea refuses it.
- **Pushing as the admin.** `./run.sh` creates a push token of the admin's
  (`secrets/push-token`, scopes `write:repository` and `read:user`) and sets a
  credential helper for the forge's address in your global Git config
  (`credential.<forge>.helper`, `scripts/git-credential.sh`), so `git push` asks for
  no password. Remove those two `helper` lines from `~/.gitconfig` to undo it.
- **New accounts.** Gitea's *Site Administration -> User Accounts*, or
  `POST /api/v1/admin/users`. Registration is closed unless the instance was set up
  with `AF_REGISTRATION=open`: every account's pushes are paid from the operator's
  wallet. Organizations are created by the admin too (*+ -> New Organization*).
- **Budgets.** Each account, a user's or an organization's, has a sponsored budget:
  10 ANT by default, and no limit for the admin (`./run.sh` sets it at every start).
  The owner pays for every push to their repositories, collaborators' included, and
  release attachments by their size. On the local network a small repository costs
  about 0.13 test tokens per archived version, so the default lasts about 75 pushes.
  The operator sets and reads budgets with the operator token:

  ```bash
  TOKEN=$(cat .local/forge/secrets/operator-token)
  curl -X POST -H "x-operator-token: $TOKEN" -H 'content-type: application/json' \
    -d '{"login":"alice","budget_atto":"20000000000000000000"}' http://127.0.0.1:3380/api/admin/budget
  curl -H "x-operator-token: $TOKEN" 'http://127.0.0.1:3380/api/admin/budget?login=alice'
  ```

- **Upload limits.** Each account sets its own on the archive's account page
  ([MAINNET.md](MAINNET.md#upload-limits)); an organization's stay at the defaults.
- **Password recovery** (there is no mail server):

  ```bash
  scripts/forge.sh gitea admin user change-password --username alice --password '...'
  ```

  The password appears in the process list and your shell's history, so choose a
  temporary one: the user must change it at the next sign-in
  (`--must-change-password=false` skips that).
- **Lost admin.** A new admin, with a random password Gitea prints:

  ```bash
  scripts/forge.sh gitea admin user create --admin --username ops --email ops@localhost.invalid --random-password
  ```

## Backups

| What | Why | How |
|---|---|---|
| `archiver/recovery-root.key` | without it, and without `archive.db`, no sealed archive can be read | copy it off the host once; it never changes |
| `archiver/recovery/*.json` | the address of each archive's recovery Pointer | copy them off the host regularly (one is written when an archive is first published) |
| `archiver/archive-key.hex` | verifies old manifests, and signs new ones | copy it off the host once |
| Gitea's database and configuration | accounts, permissions, issues, pull requests and releases are not on Autonomi | `scripts/forge.sh gitea dump` (below), regularly |
| `archiver/archive.db` | continues the archives' chains after a restore; holds the payment records and every archive's data key: as secret as the recovery root | a copy while the archiver is stopped, kept private (it is 0600) |

```bash
scripts/forge.sh stop
scripts/forge.sh gitea dump --skip-repository --file "$HOME/gitea-dump-$(date +%F).zip"
scripts/forge.sh start
```

`--skip-repository` leaves the Git repositories out: they come back from Autonomi.

After `start --new-network` or a new instance id, every repository has a new archive
and a new recovery card: copy `archiver/recovery/` off the host again. Archiving
everything again is paid again, and each repository's granularity is back to the
default (`start` says so).

## Restore

The recipes below are for the local network. A mainnet instance is recovered with
`scripts/mainnet-recover.sh` ([MAINNET.md](MAINNET.md#recover-from-zero)).

### Gitea's repositories or attachments are lost (databases kept)

```bash
scripts/forge.sh stop
scripts/forge.sh restore      # each missing repository rebuilt from Autonomi, checked, installed
scripts/forge.sh start
```

`restore` finds each archived repository's place by its id in Gitea's database,
never by the name on its recovery card. Each missing repository is rebuilt in a
staging folder, verified (manifest signature, every segment's hash,
`git bundle verify`), then moved into place. Every release attachment that is
missing or differs is put back after a hash check. Gitea's hooks are regenerated and
the archive hooks reinstalled. Running `restore` again finishes an interrupted run.

`scripts/forge.sh prove-restore --yes` does the same after moving every local copy
away on purpose, and checks the result against fingerprints taken before. A
repository its archive does not hold whole, or that the network does not serve, is
left in place and named: the run then ends `RESTORE PROOF PARTIAL`.

### The archiver's database is lost too

The recovery root and the cards are enough to read every sealed archive, but the old
archives' chains are not continued: the archiver refuses to start while recovery
cards of its instance exist without a database. With Gitea's database kept:

1. **Restore the repositories** Gitea is missing: `scripts/forge.sh stop`, then
   `scripts/forge.sh restore`. It works without `archive.db`, from the recovery root
   and the cards in `archiver/`. Keep the signing key (`archive-key.hex`) there too,
   so new archives are signed with the key browsers have pinned.
2. **Give the instance a new id,** so every repository starts a new archive: set
   `AF_INSTANCE` in `.local/forge/forge.env` to a new value, for example
   `gitea-$(openssl rand -hex 8)`. Do it after the restore, which reads the cards of
   the current id.
3. **Start the instance.** Keep the old cards and the root: the old archives stay
   readable. Set the budgets again (operator token).

`forge-cli recover` rebuilds one archive without Gitea or the archiver, for an export
or after a total loss:

```bash
.local/forge/bin/forge-cli recover --card .local/forge/archiver/recovery/<archive>.json \
  --recovery-key .local/forge/archiver/recovery-root.key \
  --devnet-state-dir .local/forge/autonomi \
  --dest /tmp/restored/alice-demo.git --artifacts-dir /tmp/restored/alice-demo.attachments
```

The output is a plain bare Git repository holding every archived ref, with the
retained history under `refs/retained/*`. The attachments are written by UUID, with
an `index.json`. On mainnet, use `--mainnet` instead of `--devnet-state-dir`.

### The archiver's signing key is lost

`archiver/archive-key.hex` signs every manifest. Without it, the archiver refuses to
start beside its database: a new key would verify none of the archives it holds.
Restore the key from its backup. Without a backup:

1. Stop the instance and move `archiver/archive.db`, with its `archive.db-wal` and
   `archive.db-shm` files, to a folder of your own (it records what the old archives
   hold).
2. Give the instance a new id, as above, and start it. Every repository starts a new
   archive, signed with a new key. The old archives stay readable with the cards and
   the recovery root. Browsers that used the archive UI remember the old key: in
   each, clear the site data of the archive's address once.

**A leaked signing key** lets its holder sign manifests and move every archive's
recovery Pointer. Stop the instance, move `archiver/archive-key.hex` aside as well,
then follow the two steps above. Keep the old cards. A sealed archive's recovery
record cannot be forged without the recovery root, but its Pointer can be moved back
to an older one: recover with `forge-cli recover --min-version` set to the last
version you trust.

### Everything is lost, including Gitea's database

This needs the network that holds the archives to still exist. The local network
ends with the host (or a full stop), so recovering from the loss of the host needs a
persistent network: a mainnet instance comes back with `scripts/mainnet-recover.sh`
from the backed-up root and cards ([MAINNET.md](MAINNET.md#recover-from-zero)). Then
hand the repositories to a new instance:

1. **Set up a new instance.** A local one with `scripts/forge.sh setup` (it stays
   stopped): put the backed-up `recovery-root.key` and `archive-key.hex` into
   `archiver/` (mode 0600) before its first start, so it keeps the same root and
   signing key. A mainnet one with `./run.sh --mainnet`, then `./run.sh stop
   --mainnet`: it has started once, with a new root and signing key of its own (back
   them up too), and the commands below need `AF_HOME=.local/forge-mainnet`. With a
   `gitea dump`, put Gitea's database back now: copy the dump's `data/gitea.db*` into
   `gitea/data/` (moving the new ones aside), its `app.ini` over
   `gitea/custom/conf/app.ini` (mode 0600), and its `data/ssh/` over
   `gitea/data/ssh/`.
2. **Put each recovered repository** at `gitea/data/repos/<owner>/<name>.git` (lower
   case).
   - **With a dump:** run `scripts/forge.sh gitea admin regenerate hooks` and
     `scripts/forge.sh install-hooks`. Then give the `archiver` account a new token
     in `secrets/service-token` (`scripts/forge.sh gitea admin user
     generate-access-token --username archiver --scopes
     read:repository,write:repository,read:user,read:admin,read:organization --raw`),
     write the dump's admin password into `secrets/admin-password`, and move
     `secrets/oauth-client.json` aside so `start` registers the archive's sign-in
     again.
   - **Without a dump:** create the owners, start the instance, and adopt each
     repository (*Site Administration -> Repositories -> Unadopted Repositories*).
     Run `scripts/forge.sh install-hooks` before anyone pushes.
3. **Attachments:** with a dump, copy them back to
   `gitea/data/attachments/<u0>/<u1>/<uuid>` (the first and second characters of the
   UUID); without one, upload them again (`index.json` names each one's release tag
   and file name).
4. **Start the instance.** It has a new instance id, so every repository starts a new
   archive: copy the new cards off the host once they appear.

Issues, pull-request discussions, accounts and permissions are not on Autonomi:
without a dump they are lost. The pull requests' commits are not: `refs/pull/*` is
archived.

## Export: no lock-in

- **Git:** `git clone --mirror` from Gitea gives every branch, tag, note and
  pull-request head, and the retained history under `refs/retained/*`.
- **Everything Gitea holds:** `scripts/forge.sh gitea dump` ([Backups](#backups)).
- **Straight from Autonomi, without Gitea:** `forge-cli recover` gives plain bare
  repositories and the attachment files.
- **The archive format** ([ARCHITECTURE.md](ARCHITECTURE.md)): segments are standard
  Git bundles (`git bundle unbundle`), and manifests are JSON in signed envelopes.

## Upgrades

- **Gitea.**
  1. Back up Gitea's database with `scripts/forge.sh gitea dump`.
  2. Update every line of `scripts/gitea.lock` from the new release's `.sha256`
     files, and verify the signature of the binary for your platform with the key
     `scripts/gitea.lock` names (Teabot <teabot@gitea.io>,
     `7C9E68152594688862D62AF62D9AE806EC1592E2`):

     ```bash
     V=<version> P=<platform>     # for example 28.4.0 and darwin-arm64
     gpg --keyserver keys.openpgp.org --recv-keys 7C9E68152594688862D62AF62D9AE806EC1592E2
     curl -fsSLO "https://dl.gitea.com/gitea/$V/gitea-$V-$P"
     curl -fsSLO "https://dl.gitea.com/gitea/$V/gitea-$V-$P.asc"
     gpg --verify "gitea-$V-$P.asc" "gitea-$V-$P"
     ```

  3. Run `scripts/forge.sh stop && scripts/forge.sh setup && scripts/forge.sh start`.
     Setup fetches and checks the new binary; start rewrites Gitea's hooks in every
     repository; Gitea migrates its database when it starts.
  4. Run the Gitea suites (`scripts/forge.sh test`).
- **The archiver.** Run `scripts/forge.sh start` (or `./run.sh`): it rebuilds the
  binaries, copies them into the instance's `bin/` and restarts a running archiver
  whose program changed. The archiver's database migrates itself when it starts.
- **The configuration.** `app.ini` is written once, at setup. To apply a newer
  setup's settings, compare it with the template in `scripts/forge.sh`, or set up a
  new instance and move the data.
- **From Gittonomi, antforge's former name.** Nothing stored changes: the archive
  format, the hook protocol, the recovery cards and every Autonomi address are the
  same, and instances keep their repositories.
  1. Point your clone at the new address (GitHub also redirects the old one):
     `git remote set-url origin https://github.com/grumbach/antforge.git`.
  2. To rename the checkout's folder too, stop its instances first (`./run.sh stop`).
     The next start updates the paths in each instance's configuration and hooks,
     and `./run.sh` points Git's credential helper at the new place.
  3. The next `scripts/forge.sh start` (or `./run.sh`) renames the forge in Gitea's
     page titles (`APP_NAME` in `app.ini`), once Gitea is stopped.
  4. The mainnet key and the demo's backups stay in `~/.gittonomi`, which is used
     while `~/.antforge` does not exist ([MAINNET.md](MAINNET.md#set-up-before-the-rename));
     `scripts/demo.sh` still reads `GITTONOMI_DEMO_BACKUPS`, now
     `ANTFORGE_DEMO_BACKUPS`.

## Granularity

Repository admins change it in the archive UI: the repository's *Settings* tab,
*Archive granularity*. It is a paid setting, so it changes only from a sign-in to the
archive's pages through Gitea ([API.md](API.md)); a Gitea token only reads it:

```bash
curl -H "Authorization: token $GITEA_TOKEN" \
  http://127.0.0.1:3380/api/repos/alice/demo/archive-settings
```

The value is 1 to 256 (default 256). It applies from the next archived version and
never selects history.

## Troubleshooting

- **"refusing the push: the archiver could not be reached".** The archiver is down,
  so every push is refused by design. Run `./run.sh status`, then `./run.sh`.
- **"refusing the push: the archive refused it: ..."** The reason follows: the
  owner's budget is spent, the push is over an upload limit, the wallet cannot pay...
  Each says what to do.
- **"changes accepted earlier could not be archived ...; pushes wait until that is
  resolved".** Gitea holds history the archive could not store (the reason is the
  repository's last error, in the archive UI). When the reason names a change the
  owner can undo (a branch name), undo it. Otherwise move the history into a new
  repository ([below](#moving-a-repositorys-history-into-a-new-repository)).
- **A push stays "archiving" and `status` is degraded.** Read the repository's last
  error in the archive UI. After many hours the local network can degrade ("Got 0
  quotes"): `./run.sh stop --local`, then `./run.sh --local` starts a new network and
  archives every repository again (set any budgets again). Do this only when Gitea's
  repositories are intact.
- **"Gitea did not become healthy".** Read `.local/forge/logs/gitea.out` and
  `.local/forge/gitea/log/`, and check that the port is free.
- **"the archiver stopped while starting".** `start` prints the archiver's last log
  lines with its reason, for example a signing key missing beside its database, or
  recovery cards of this instance without a database
  ([Restore](#the-archivers-database-is-lost-too)).
- **"Gitea refused forge-admin's password from .../secrets/admin-password".** The
  password was changed since setup: write the current one into that file (one line,
  mode 0600), then start again.
- **"does not match scripts/gitea.lock".** The Gitea binary in `.local/tools/` is not
  the pinned one. Move it away, then run `scripts/forge.sh setup` again.
- **A repository copied in by hand has no archive hooks.** Run
  `scripts/forge.sh install-hooks`.
- **"the repository's history is larger than the archiver can fetch at once".** Its
  archive cannot continue and pushes are refused. Export it (`git clone --mirror`) and
  split or shrink its history into a new repository.
- **Gitea's maintenance actions for missing repositories** (*Site Administration ->
  Maintenance*): do not use them here. A repository whose Git directory is lost is
  restored from the archive (`scripts/forge.sh stop`, then `scripts/forge.sh
  restore`).
- **The checkout was moved or renamed.** The instance's configuration and hooks name
  absolute paths. Run `./run.sh stop`, then `./run.sh --local`: `start` rewrites the
  paths and every repository's hooks, and refuses while anything started at the old
  place still runs.

## Moving a repository's history into a new repository

Pushes accept branches, tags and notes only (`refs/pull/*` and `refs/retained/*` are
the forge's), so the retained history (force-pushed-away and deleted commits) goes in
as tags. From a mirror clone, or from `forge-cli recover`'s output:

```bash
git clone --mirror http://127.0.0.1:3300/alice/old.git old.git && cd old.git
NEW=http://127.0.0.1:3300/alice/new.git
git push "$NEW" 'refs/heads/*:refs/heads/*' 'refs/tags/*:refs/tags/*' 'refs/notes/*:refs/notes/*'
git for-each-ref --format='%(objectname):refs/tags/retained/%(objectname)' refs/retained \
  | xargs -n 100 git push "$NEW"
```

Keep the old repository's recovery card: its archive stays readable.
