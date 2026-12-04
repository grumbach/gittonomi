# Architecture

This document describes antforge as it runs: the components, the path of a push,
what is stored where, the archive format, the keys, payments, and how everything is
rebuilt. To use it, start with the [README](../README.md) and the
[guide](GUIDE.md). For running an instance, see [OPERATIONS.md](OPERATIONS.md); for
the mainnet mode, [MAINNET.md](MAINNET.md); for the security model,
[SECURITY.md](SECURITY.md).

## A maintained forge plus a narrow sidecar

The features people expect from a forge are mature in existing forges: accounts,
teams, permissions, issues, pull requests, reviews, releases, search, a web UI, and
Git over HTTP and SSH. antforge reuses one instead of rebuilding them:

- **Gitea 28.4.0, unmodified**, is the forge. It is the official release binary,
  pinned by SHA-256 in `scripts/gitea.lock` and checked whenever it is installed or
  started.
- **The archiver** (`forge-server archiver`) is the only new server. It stores the
  complete history of every repository, and its release attachments, on Autonomi,
  and rebuilds them from Autonomi alone.
- **They meet at Git hooks and Gitea's REST API.** Gitea runs the hook programs
  (`forge-server hook ...`) from Git's template directory (`[git.config]
  init.templateDir`), so every repository Gitea creates or forks gets them.

The archiver does not use Gitea's webhooks. They would need Gitea's egress policy to
allow loopback, which would let every user's webhooks reach this machine's services.
Gitea keeps `[security] EGRESS_MODE = lax` with no non-public host allowed, so
webhooks reach public hosts only.

## Components

| Component | Owns (authoritative) | Holds (disposable or derived) | Process, storage |
|---|---|---|---|
| Gitea | accounts, sessions, organizations, teams, permissions, repositories (names, ids, visibility), issues, pull requests, reviews, releases, live refs | its Git repositories and release attachments (both rebuildable from Autonomi), search indexes | `gitea web`, `gitea/data/gitea.db`, `gitea/data/repos/` |
| Archiver | the archive signing key, each archive's data key, the recovery root, job state, each archive's head, payment records | mirrors, view repositories, segment and manifest caches | `forge-server archiver`, `archiver/archive.db` |
| Hook programs | nothing | nothing | `forge-server hook ...`, run by Gitea inside each repository |
| Autonomi | sealed segments, manifests, recovery records and attachments; one Pointer per archive; public zips, when asked for | nothing | `./run.sh --local`: 25 `ant-node` nodes in one `forge-devnet` process, with a local EVM chain (Anvil); `./run.sh --mainnet`: Autonomi's public network |
| Browsers | nothing | verified pieces, the pinned archive key, the newest version seen per archive | the archive UI (`web/`, served by the archiver) |

An instance lives in one folder: `.local/forge/` for `./run.sh --local` and
`.local/forge-mainnet/` for `./run.sh --mainnet`. Everything listens on 127.0.0.1.

## The path of a push

```mermaid
sequenceDiagram
  participant Dev as git push
  participant G as Gitea (receive-pack)
  participant H as hooks (forge-server hook)
  participant A as Archiver
  participant N as Autonomi
  Dev->>G: objects + ref updates (HTTP or SSH)
  G->>H: pre-receive (objects in the quarantine)
  H->>H: ref policy, measure the push
  H->>A: POST /hooks/admission (signed)
  A-->>H: ok (reserved, who pays) or the reason it cannot be archived
  H-->>G: exit 0 / 1 (fail closed)
  G->>H: reference-transaction (prepared)
  H->>H: keep what the update drops under refs/retained/<oid>
  G->>H: post-receive
  H->>A: POST /hooks/settled (signed: settle, archive now)
  A->>G: ls-remote + fetch (service token)
  A->>A: snapshot, build the segment (git bundle), seal it
  A->>N: store the segment, then the signed and sealed manifest
  A->>A: commit (compare-and-swap of the head version)
  A->>N: store the sealed recovery record, move the Pointer
  A->>G: commit status "archived on Autonomi in manifest vN"
```

1. **Policy.** Only `refs/heads/*`, `refs/tags/*` and `refs/notes/*` can be pushed,
   with names the archive can store. `refs/retained/*` and `refs/archive/*` belong
   to the archive, `refs/pull/*` to Gitea, and AGit (`refs/for/*`) is disabled.
   Wiki pushes and tags of trees or blobs are refused.
2. **Admission.** The hook measures the push in Git's quarantine: new objects and
   their sizes, the largest commit, refs, tags and the size of the commit walk. The
   archiver resolves the repository by id through Gitea's API (never trusting the
   hook's view), checks the push against the archive's limits, the owner's budget
   and upload limits and the wallet, and reserves the cost. No answer means no.
3. **Retention.** Before any ref loses the object it points at (a force-push, a
   deleted branch or tag, a moved tag, through Git, the web UI or the API), the
   `reference-transaction` hook keeps that object under `refs/retained/<oid>`. The
   archiver then stores it even if it never saw it.
4. **Archiving.** One job per archive. It fetches `refs/heads`, `refs/tags`,
   `refs/pull`, `refs/notes` and `refs/retained` into the archiver's mirror. It
   keeps the snapshot only if the fetched refs equal one `ls-remote` advertisement
   and the repository's id still resolves to the same name and visibility. It writes
   the new objects as one Git bundle segment, or as a checkpoint, a bundle of the
   whole history, when the granularity says so.
5. **Recovery Pointer.** After each commit the archive's Pointer is moved to a new
   recovery record for the head (see [Archive format](#archive-format)).
6. **Reconciliation.** Every 30 seconds the archiver lists every repository Gitea
   has and re-reads each archive. Then, for at most 10 seconds, it stores new release
   attachments, a few per archive. This catches what no hook sees: forks, pull
   request heads, deleted repositories, attachments, and branches or tags changed in
   Gitea's pages or API.

A change of pull-request heads alone (their commits are archived already) waits for
the next push or an hour (`AF_PULL_BATCH_SECS`, default 3600): the owner pays for
every version, and anyone who can read a repository can open pull requests.

## Paying for storage

Writes to Autonomi cost tokens (per chunk, at least three chunks per write) and gas.
The forge accepts a push only if the archive can store it and its owner can pay.

- **One wallet pays: the operator's.** With `./run.sh --local` it is the local
  network's funded test key. With `./run.sh --mainnet` it is the wallet whose key
  `./run.sh` asked for. The archiver never holds, moves or pays with anyone else's
  key, and no endpoint takes one.
- **Each account has a budget** (10 ANT by default). The operator sets another with
  `POST /api/admin/budget` ([API.md](API.md)). `./run.sh` gives its admin account no
  limit.
- **Each account has upload limits**: the most one push may be estimated to cost
  ([MAINNET.md](MAINNET.md#upload-limits)). The account sets them on the archive's
  account page; a push over them is refused with the estimate, the limit and that
  page's address.
- **The estimate** uses the highest chunk price, Pointer price and gas of one write
  ever observed, kept in `archive.db` and raised by every measured payment. A price
  not observed yet counts at four times the local network's. It covers the
  segments a push may be split into, a manifest and a Pointer per version, and any
  checkpoint or compaction it may set off.
- **Reservations.** An accepted push reserves its estimate on the owner's budget and
  on the wallet's tokens and gas. Admissions are decided one at a time, so two
  pushes never count the same funds. A reservation is released once the change is
  archived, or after 15 minutes when Gitea never settled it.
- **Measured, not estimated.** Each write's cost is the difference of the wallet's
  balances around it, read with no transaction pending. Every write is journaled
  before it starts. One whose cost cannot be measured keeps its estimate, marked
  unmeasured, and is counted, never as zero.
- **Figures are private.** A refusal names budget and wallet figures only to the
  owner; collaborators learn why, not how much.

The estimate is not a quote: prices can rise between two pushes, so one push can
cost more than estimated. The account page shows every payment.

### On mainnet: the spend guard

On mainnet the store is wrapped in a spend guard. It pays nothing while the wallet
holds no more than its floors (`./run.sh` sets them to 0), and nothing at all after
a payment that did not finish cleanly: a marker, `archiver/spending-halted`, is
written and synced before each payment and removed only once the payment was
measured and recorded. While it exists, after any restart too, nothing is paid
until the operator has checked the wallet's transactions and removed it.
`./run.sh status` shows it. How the wallet's key is kept and checked is in
[MAINNET.md](MAINNET.md#what-protects-your-funds).

### Limits

| Limit | Value |
|---|---|
| One object | 32 MiB |
| One segment | 64 MiB (a larger change is split into parts) |
| An archive's mirror | 256 MiB of packs |
| A manifest | 4 MiB of payload, 256 segments |
| Branches, tags and notes | 10,000, of which pull-request heads take at most 5,000 |
| One push | 500,000 objects; a pack of at most 1 GiB (`receive.maxInputSize`) |
| `owner/name` | 200 bytes |
| An archive's history | 128 MiB (half the mirror, so a fetch always fits), and under 127 segment caps, so a compaction can always make room |

## Storage boundary

| Kind | Where | If it is lost |
|---|---|---|
| **Durable:** sealed segments, manifests, recovery records and release attachments; one Pointer per archive; public zips asked for | Autonomi | the history is gone (the network replicates it across nodes; the local test network keeps it only while it runs) |
| **Disposable copies:** Gitea's Git repositories and attachment files; the archiver's mirrors, views and caches; clones | local disk | rebuilt from Autonomi (`scripts/forge.sh restore`, or by the archiver itself for its own copies) |
| **Metadata:** accounts, permissions, issues, pull requests, release titles and notes, repository names and ids | Gitea's database | not on Autonomi: back it up (`scripts/forge.sh gitea dump`) |
| **Archive state:** each archive's head, the addresses and hashes of what was stored, the per-archive keys, jobs, payments | `archiver/archive.db` | every archive stays recoverable from the recovery root and its card; archiving continues as new archives once the instance has a new id ([OPERATIONS.md](OPERATIONS.md)) |
| **Secrets** | see [Keys and secrets](#keys-and-secrets) | see there |

No local file or database row is a fallback copy of the history. `archive.db` keeps
only addresses and hashes. With the caches cold and Autonomi unreachable, archive
reads fail (`503 manifest not available from Autonomi`); they never fall back to
anything local.

## Archive format

- **Archive id:** `sha256("autonomi-forge/archive-id/v1" || forge_instance ||
  repository_id)`. A rename keeps the archive; a deleted repository's name reused
  later gets a new archive.
- **Segment:** a Git bundle (v2, SHA-1 repositories only), either incremental or a
  checkpoint. Its tips are the new ref targets, and its prerequisites the archived
  commits its new commits stand on. Its pack is self-contained (no delta against an
  object outside it) and built deterministically, so a retry produces the same
  bytes.
- **Manifest** (`autonomi-forge/manifest/v1`, strict JSON: unknown fields and
  duplicate keys rejected, integers at most 2^53-1, lists sorted and unique):
  - the archive id, the forge instance, the repository id, name and visibility;
  - the version, the previous manifest's hash and address;
  - HEAD and every archived ref with its object id;
  - the segment list, each with its SHA-256, size, pieces (64 KiB each, by
    SHA-256), tips and prerequisites.

  Manifests are cumulative: the latest one alone restores the repository.
- **Envelope:** `{payload_b64, alg: "ed25519", key_id, sig_b64}`. The signature
  covers `"autonomi-forge/manifest/v1\0" || payload`.
- **Sealed blob:** `"AFP1" || nonce(24) || ciphertext || tag(16)`,
  XChaCha20-Poly1305 under the archive's random 32-byte key. The associated data is
  `archive_id || sha256(plaintext)`, so a blob cannot be moved to another archive or
  slot. Segment and manifest nonces are random and kept with the job; attachment and
  recovery-record nonces are derived from their content. A retried upload sends the
  same bytes either way. A read checks, in order: the stored hash, decryption and
  authentication, the plaintext hash, then the signature (manifests) or
  `git bundle verify` (segments).
- **Recovery record** (`autonomi-forge/recovery-record/v1`): the archive's data key,
  and the addresses and hashes of the head manifest, of every segment it lists and
  of every release attachment. It is sealed (`"AFK1"`) under
  `HMAC-SHA256(recovery_root, "autonomi-forge/recovery-record-key/v1" ||
  archive_id)`, stored on Autonomi, and the archive's Pointer targets it.
- **Pointer:** the archive's one mutable record on Autonomi. Its owner key (ML-DSA-65)
  is derived from the archive key's seed and the archive id. It never moves to a
  lower version, or to another record at the same version.
- **Recovery card** (`archiver/recovery/<archive>.json`): the archive id, the
  Pointer's address, the archive's public key and its key id, the instance id, the
  repository's id and name, and whether the archive is sealed. It holds no key, but
  it names the repository (a private one too), and the Pointer's address cannot be
  derived without the signing key: keep the cards private, with the recovery root.

**Every new archive is sealed,** public repositories' included. A repository can
change visibility at any time: nothing of an archive is ever stored in clear, and
reads follow Gitea's current permission for the caller.

**A public zip is published only on request.** For a public repository, someone who
can push asks for one of the archived head on the Archive tab
(`POST /api/repos/{owner}/{repo}/public-zip`). A worker of its own then runs
`git archive --format=zip` on that version's default branch, read from the verified
view with `export-subst` off, and stores the zip as an ordinary public file: its
address is all anyone needs to download it (at `https://try.autonomi.com/#ADDRESS` on
mainnet, or with `ant file download`). It is paid from the owner's budget, outside
any push's reservation (a zip waiting holds none), and a version is stored once
(`public_zips` in `archive.db`). A repository admin can make it automatic
(`public_zip_auto`): each commit of a new version then queues its zip in the same
transaction, replacing one still waiting, so pushes close together share the newest
version's.

The last word comes inside the paid write (`put_public_paid_if`), after every wait of
the wallet's (its locks, the settlement of earlier payments, the spend gate's balance
read) and just before anything is sent: the repository's default branch, as Gitea
serves it to an anonymous visitor at that moment, must still be the archived one and
point at the zip's commit (`ForgeApi::public_head`), and an automatic zip's switch
must still be on. Otherwise
it is withdrawn: nothing is sent or paid, and the payment is recorded as
`withdrawn`. Which versions are candidates at all is decided when they are archived:
a job records whether the repository was public at every look it took around its
snapshot and whether the archiver saw it private meanwhile (`snapshot_public`,
`private_seen`: a job's look, the reconciler's every 30 s, a push's admission, a
zip's own checks). The commit of a version from such a snapshot lists it in
`public_versions`; an interim version (a change archived in parts keeps the previous
head) never is. Any sight of the repository private turns the automatic publication
off. The zip worker runs beside the archive worker: building a zip never holds up
archiving, but paid writes take turns (one paid step at a time, from its payment to
its record, holds the archiver's pay turn, so the spending halt's marker always
belongs to one write), so a zip being uploaded can delay a push's upload by as long. A zip that will not be published (not public, too large, no default
branch) settles its request and keeps the reason (`public_zip_problems`) for the
Archive tab; one whose upload fails is retried, and `/api/health` reports it after a
minute.

## Complete history and granularity

**Every object that was ever reachable from a branch or tag is archived.** There is
no depth cutoff, no branch left out and no loss on a force-push, and no setting
changes that. Retention keeps what a push drops; a restore recreates
`refs/retained/<oid>` for every archived tip no ref reaches, so that history stays
reachable. The flip side: a force-push does not remove a pushed secret from the
archive. Rotate the secret.

**Granularity** is the one archive setting, changed by a repository's admins on the
archive page: `max_segments`, the most segments one version may list (1 to 256,
default 256).

- A version that would list more is written as one **checkpoint** holding the
  complete history. 1 makes every version a checkpoint: the fewest downloads to
  restore, the most storage. 256 keeps one small segment per push.
- A checkpoint over the 64 MiB cap is preceded by a **compaction**: a run of
  adjacent segments that fits the cap becomes one, by concatenating their packs as
  they are, so it is never larger than what it replaces.
- A change too large for one segment is **split** into parts, one interim version
  each.
- Segments never share an object, so their sizes add up to the history's.
- A change applies from the next version. Nothing stored is rewritten.

## Consistency

- **Every observed snapshot is kept.** A snapshot is the refs of one advertisement,
  HEAD, the name, and the retained tips the archive lacks. It counts only once the
  repository's id still resolves to the name and visibility that were fetched.
- **Resumable phases.** Each job persists `snapshotted`, `built`,
  `segment_stored`, `manifest_signed`, `manifest_stored`, `committed`, and every
  retry reuses the bytes already made, so a version is never signed twice with
  different content.
- **Compare-and-swap commit.** One SQLite transaction moves the head from `v - 1` to
  `v`, records the manifest, and queues the Pointer update and the commit statuses.
  A push that lands meanwhile starts another round.
- **Freshness.** Browsers and the CLI keep `(key_id, version, payload_sha256)` per
  archive: a lower version (rollback) or the same version with another hash
  (equivocation) is refused.
- **Durability lag.** A push is durable once it is archived: seconds on the local
  network for a small repository, minutes on mainnet. Until then only Gitea has it.
  The archive page says *Archiving* until it shows the new version.

Not defended: withholding newer manifests (a freeze), and a visibility flip or a
rename swap made and undone within one fetch, about a second.

## Keys and secrets

All under the instance folder, mode 600, ignored by Git.

| Secret | Where | Used for | If lost or leaked |
|---|---|---|---|
| Archive signing key (Ed25519) | `archiver/archive-key.hex` | signs manifests and peer tickets; derives the Pointers' owner keys | lost: the archiver refuses to start beside its database; restore it from its backup, or give the instance a new id ([OPERATIONS.md](OPERATIONS.md)). Leaked: forged manifests and movable Pointers; there is no rotation yet |
| Per-archive data keys | `archive.db`, and each archive's sealed recovery record | seal segments, manifests and attachments | recoverable from the record with the root |
| Recovery root (32 bytes) | `archiver/recovery-root.key` | seals every recovery record | **lost together with `archive.db`: the archives cannot be read.** Back it up off the machine. Leaked: with the cards, anyone can read every archive |
| Recovery cards (no key in them) | `archiver/recovery/` | where each archive's Pointer is | rebuilt from `archive.db`; back them up with the root |
| Hook secret | `secrets/hook-secret` | signs hook requests | leaked: forged admissions and notices, each re-checked through Gitea |
| Service token | `secrets/service-token` | the archiver reads repositories and releases and posts statuses (a site admin's token) | leaked: read and write access to every repository |
| OAuth client | `secrets/oauth-client.json` | the archive UI's sign-in with Gitea | leaked: the client can be impersonated |
| Operator token | `secrets/operator-token` | budgets, `archive-now` | leaked: budgets can be changed |
| Admin password, push token | `secrets/admin-password`, `secrets/push-token` | `./run.sh`'s browser sign-in and password-free `git push` | leaked: the admin account |
| Payment wallet | local: the test network's funded key; mainnet: `~/.antforge/mainnet-wallet.key` (folder 700, file 600; in `~/.gittonomi/` for a [setup from before the rename](MAINNET.md#set-up-before-the-rename)) | pays for storage | test tokens locally; on mainnet the wallet can be emptied, so it should hold only what may be spent |

## Recovery

| Loss | Needs | Command |
|---|---|---|
| Gitea's repositories or attachment files (local network) | `archive.db`, or the cards and the root | `scripts/forge.sh stop && scripts/forge.sh restore`, then `./run.sh --local` |
| Every local copy of the history (local network) | the cards and the root | the same; proven by `scripts/forge.sh prove-restore --yes` |
| The archiver's database too (local network) | the cards and the root | `scripts/forge.sh restore`, then a new instance id ([OPERATIONS.md](OPERATIONS.md)) |
| Gitea's database | a `gitea dump` backup | Gitea's restore; Git history and attachments come back from Autonomi |
| Every repository and release attachment, on mainnet | a clone of this repository, the root and the cards | `scripts/mainnet-recover.sh --kit DIR` ([MAINNET.md](MAINNET.md#recover-from-zero)) |

On mainnet, `restore` and `prove-restore` are refused: repositories come back from
the root and the cards alone.

A restore applies each segment with Git into an empty staging repository, after
checking its hash and `git bundle verify`, sets the manifest's refs and HEAD, runs
`git fsck --full` with the rules Gitea applies when it receives, and only then moves
the repository into place. Restoring reads; it pays nothing.

## The archive UI and WebRTC

The archiver serves a browser app (`web/`, built into the binary): code, history,
diffs, the archived versions, the signed head manifest, the retained history,
storage, settings and the account page. Everything it shows is rebuilt in the
browser from bytes it verified itself:

- pieces and segments are checked against the signed manifest's SHA-256;
- `gitstore.js` unpacks each bundle with its own inflater and stores every object
  only under the SHA-1 its bytes hash to;
- branches and tags come from the signed manifest;
- Markdown is escaped first, with only http(s), mailto and relative links kept.

An open page follows new versions through `/wait` and fetches only the new segment.

- **Sign-in** is Gitea's: OAuth2 authorization code with PKCE (S256), bound to the
  browser that started it. The archiver keeps the access token; the page trades a
  one-use code for a session bearer token. A user keeps at most 4 sessions.
- **Archive accounts** (budgets, limits, payments) are bound to Gitea's permanent
  account ids, because names can change hands.
- **Peer transfer.** Signed-in browsers exchange pieces over WebRTC data channels.
  Each peer presents an archiver-signed ticket for that archive and session (120 s,
  renewed). Each connection is bound to both peers' DTLS certificates. Every piece
  is checked against the signed manifest before it is used, and a peer serving a bad
  piece is banned. Missing pieces come over HTTP from the archiver, which reads from
  Autonomi when its cache is cold.
- **WebRTC is never authoritative.** It only carries content whose hash is already
  in a signed manifest. Peers were tested on one machine; across NATs they would
  need STUN or TURN.

The page trusts the JavaScript the archiver serves. To check an archive without
trusting the archiver, verify the manifest and the bundles yourself
([API.md](API.md), "Verifying it yourself").
