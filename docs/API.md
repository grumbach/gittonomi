# API

Programs work with Gittonomi over two HTTP APIs:

- **Gitea's API, to write and to read the live state.** It is Gitea's own,
  unchanged: repositories, contents, branches, issues, pull requests, releases. Its
  reference is served by the instance at `http://127.0.0.1:3300/api/swagger`
  (`3400` for the mainnet instance).
- **The archiver's API, to read the archived state.** Every answer names the signed
  manifest version it reflects, and its contents come from segments verified against
  that manifest. `/wait` blocks until a newer version is archived.

The addresses below are those of `./run.sh --local`: Gitea on 3300 and the archiver
on 3380. The mainnet instance uses 3400 and 3480. [ARCHITECTURE.md](ARCHITECTURE.md)
explains the parts; the hook protocol is at the end of this page.

## Authentication

| Where | Header | Notes |
|---|---|---|
| Gitea | `Authorization: token <token>` | A personal access token (Gitea: *Settings > Applications*). Its scopes cap it: `read:repository` reads, `write:repository` writes, `read:user` is needed for `/user`. |
| Archiver, programs | `Authorization: token <Gitea token>` | The archiver asks Gitea on every request what this token may read. A token reads; changes (archive settings, upload limits) need a browser session. |
| Archiver, browsers | `Authorization: Bearer <session>` | A session from signing in with Gitea (below). |

**Signing in to the archive pages** (OAuth2 authorization code with PKCE):

1. `GET /auth/login?return=PATH` sets the `af_signin` cookie, which binds the sign-in
   to this browser, and sends it to Gitea's sign-in. The first time, Gitea asks the
   account to authorize *Autonomi archive* for `read:repository` and `read:user`.
2. Gitea comes back to `/auth/callback`, which sends the browser to
   `/#signin=<code>`.
3. The same browser trades the code, within 60 seconds, for its session:
   `POST /auth/claim {code}`.

`GET /api/session` answers `{login}` for a live session. `POST /api/logout` ends it.
A user keeps at most 4 sessions: a fifth sign-in ends the oldest, and a restart of
the archiver ends them all. An ended session gets `401 {"error":"sign in first"}`
where a session is needed, and is read as an anonymous caller elsewhere. The
archiver never takes a password.

Every request's `Host` must be the archiver's own address (`421` otherwise).

## Writing through Gitea

Use Gitea's API as documented by Gitea. Two things are specific to Gittonomi:

- **Every change goes through the archive's checks.** A commit made through Gitea's
  API or pages is pushed by Gitea into the repository, so it passes the same
  admission as `git push` and can be refused for the same reasons. Branches and tags
  created there bypass `pre-receive`; the `reference-transaction` hook then lets
  them point only at commits the repository already holds.
- **What cannot be archived is off:** wikis, Git LFS, Actions, packages, imports by
  URL, pull requests from forks and issue attachments ([GUIDE.md](GUIDE.md#limitations)).

Example: one commit with two files through Gitea, then wait until it is archived.

```bash
FORGE=http://127.0.0.1:3300 ARCH=http://127.0.0.1:3380 TOKEN=...   # a Gitea token with write:repository
json() { node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>console.log(JSON.parse(s)[process.argv[1]]))' "$1"; }
SHA=$(curl -s -H "Authorization: token $TOKEN" $FORGE/api/v1/repos/alice/demo/contents/README.md | json sha)
V=$(curl -s -H "Authorization: token $TOKEN" $ARCH/api/repos/alice/demo/refs | json version)
curl -s -X POST -H "Authorization: token $TOKEN" -H 'content-type: application/json' \
  $FORGE/api/v1/repos/alice/demo/contents -d @- <<EOF
{"branch":"main","message":"docs: update",
 "files":[{"operation":"update","path":"README.md","sha":"$SHA","content":"$(printf '# demo\n\nUpdated.\n' | base64)"},
          {"operation":"create","path":"NOTES.md","content":"$(printf 'hello\n' | base64)"}]}
EOF
curl -s -H "Authorization: token $TOKEN" "$ARCH/api/repos/alice/demo/wait?after=$V&timeout=60"   # {"changed":true,"version":V+1,...}
```

## Reading the archived state

| Method and path | Result |
|---|---|
| `GET /api/info` | the forge's origin and instance, how the pages sign in, and the archive's public key (`archive_key.public_key`, 32 bytes in hex) |
| `GET /api/archive-key` | the archive's public key alone |
| `GET /api/agent` | a machine-readable summary of this read API |
| `GET /api/archives` | the archived repositories the caller may read |
| `GET /api/repos` | every repository the caller may read in Gitea, with its archive state (`version` 0: nothing archived yet). It reads Gitea's search 50 at a time, up to 10,000; `X-Repos-Complete: false` means it stopped there |
| `GET /api/health` | anyone: counts only (archives by state, sealed, with errors, archiving), `oldest_unarchived_push_secs`, `pointer_lag_secs`, `pointers_pending` (archives whose recovery Pointer is not yet at their head), release attachment counts, `public_zips_failing` (archives whose public zip upload keeps failing), the worker, the Autonomi client's counters, and `status` `ok` or `degraded` with `problems` |

Every path below is under `/api/repos/{owner}/{repo}`.

| Method and path | Result |
|---|---|
| `GET /` | status: `head_version`, `change_gen` and `clean_gen` (archiving while they differ), lags, `last_error`, `visibility`, `repository_visibility`, `sealed` |
| `GET /refs` | from the signed head manifest: `version`, `manifest_sha256`, `key_id`, `head`, `refs[]`, and the visibility fields |
| `GET /tree?ref=&path=` | directory entries: `name`, `path`, `type` (file, dir, symlink, submodule), `oid`, `size` |
| `GET /blob?ref=&path=` | the file's bytes; `X-Git-Oid`, `X-Git-Commit` |
| `GET /commits?ref=&path=&limit=` | archived history, newest first (`limit` at most 200, `has_more`) |
| `GET /wait?after=N&timeout=S` | returns when a version above N exists (`changed: true`) or after S seconds (at most 60); `null` for a readable repository not archived yet |
| `GET /manifest[?version=N]` | the signed manifest envelope, to verify yourself |
| `GET /segments/{sha}/pieces/{i}` | one 64 KiB piece of a segment the current head manifest lists (`404 {"error":"segment not in the current manifest"}` otherwise) |
| `GET /storage` | where the archive lives: the Autonomi addresses of the Pointer (with the version it targets) and how many manifest versions are stored; the hot cache; what the database keeps; the release attachments stored (at most 1,000 listed; a draft release's only for callers who can write); `public_zips` (newest first: `version`, `commit`, `name`, `address`, `bytes`, `sha256`, `published_at`, and `download_url`, the `https://try.autonomi.com/#ADDRESS` link on mainnet, `null` on a local devnet), `public_zip_request` (`null`, or `{version, last_error}` while one is being stored), `public_zip_problem` (`null`, or `{version, reason, at, permanent}`: why the last one asked for was not published; `permanent`: asking again for that version cannot help), `public_zip_auto` (`true`: new versions get one), `public_zip_head_eligible` (the head was archived while the repository was public), `can_publish_zip` and `can_set_zip_auto` (what this caller, signed in to these pages, may do); reads since start, from the cache or from Autonomi |
| `POST /public-zip` | the archived head's default branch, of a public repository, as one public zip on Autonomi, which anyone can download by its address. An optional body, exactly `{"version": N}` sent as `application/json`, names the version the page showed. Someone who can push, signed in to the archive pages: `202 {version, queued}`, stored a moment later and listed by `/storage`; `200 {version, published: true}` when that version has one already. `400` for another body (or one not sent as JSON), `401` signed out, `403` for a token or a reader, `409` for a private repository, one with nothing archived, a `version` that is no longer the head, a head archived while the repository was not public, or a version whose zip cannot be published (`public_zip_problem` with `permanent`). Paid from the owner's budget, like a push |
| `POST /public-zip/auto` | `{enabled}`: with `true`, the newest archived version gets a public zip after each push (a branch, a tag, a release's tag; pushes close together share one), while the repository is public; the archived head gets one at once if it has none and can be published (archived while public, not refused for good: else `queued: false`). With `false`, an automatic zip waiting is dropped too (one asked for with `POST /public-zip` stays). Repository admins, signed in to the archive pages: `{enabled, queued}`. `401` signed out, `403` for a token or a non-admin, `409` to turn it on for a private repository, `400` for another body |
| `GET /settings` | the repository as Gitea has it, its refs and retained tips, what a restore downloads, and payment: who pays (`paid_by`: always `sponsor`, the archiver's wallet), this repository's uploads and costs; the owner's `budget_atto` and `remaining_atto` only for the owner (or an organization's admins) signed in to the archive pages |
| `GET /archive-settings` | `{max_segments, min, max, default, segments_listed, head_version, applies}` |
| `POST /archive-settings` | `{max_segments}` (1 to 256): repository admins, signed in to the archive pages (a token gets `403`). Applies from the next version. Anything else: `400` |
| `POST /tickets` | `{holder_pub, role: fetch\|seed}`: a signed ticket for peer transfer (signed in) |

- `/refs`, `/tree`, `/blob` and `/commits` name the version they reflect in the
  `X-Archive-Version` header, and its payload's SHA-256 in `X-Manifest-SHA256`.
  Their JSON answers carry `version` too, and so do `/wait` and `/storage`.
- **Visibility.** `visibility` is how the archive is stored (`private`: sealed, as
  every new archive is); `repository_visibility` is Gitea's, now (`public` or
  `private`); `sealed` is `true` or `false`. The items of `GET /api/repos` carry
  Gitea's visibility under `visibility`.
- **`ref`** is a branch or tag name in the signed manifest, short or full, or a
  commit id this version archived (its refs, and the history pushes rewound or
  deleted). A full name (`refs/heads/x`, `refs/tags/x`) matches exactly; then a
  commit id; then a short name, the branch before the tag. The default is the
  manifest's HEAD.
- **Where the bytes come from.** The database holds only metadata. Manifests and
  segments come from the archiver's cache or from Autonomi, and must hash to the
  committed values. With the cache cold and Autonomi unreachable, `/manifest`, the
  pieces and the content endpoints answer `503` (`manifest not available from
  Autonomi: ...`).
- **Rate limits.** Pieces: 200 a second for each signed-in session, and 200 a second
  shared by everyone else; 32 MiB a second of piece bytes for all callers together.
  Past either: `429` with `Retry-After: 1`.

**Peer transfer.** Browsers connect to `/ws/signal` (WebSocket; the `Origin` must be
the archiver's). The first message, within 5 seconds, is `{"t":"auth","session":...}`.
Then `join` (with a ticket for the archive), `have`, `want` and `signal` relay
WebRTC offers between holders of tickets for the same archive.
[ARCHITECTURE.md](ARCHITECTURE.md#the-archive-ui-and-webrtc) has the limits.

## The account and payments

Amounts are decimal strings in atto (tokens) and wei (gas), 10^18 per unit.

| Method and path | Body | Result |
|---|---|---|
| `GET /api/account` | | signed in: `paid_by` (`sponsor`), `budget_atto`, `budget_is_default`, `budget_unlimited` (the admin's, set by `./run.sh`), `remaining_atto`, `limits` (`max_push_atto`, `max_push_gas_wei`, `atto_is_default`, `gas_is_default`, `default_atto`, `default_gas_wei`), `sponsored` totals (`writes`, `bytes`, `storage_atto`, `gas_wei`, and the part not measured: `estimated_atto`, `estimated_writes`), `repos` (totals per archive) and `payments` (the newest 50, each with `status` `done`, `failed`, `interrupted`, `started` or `withdrawn` (a public zip not uploaded at the last check: nothing paid), and `measured: false` when the amounts are the estimate) |
| `POST /api/account/limits` | `{max_push_atto, max_push_gas_wei}` (whole numbers above 0, as strings; `null` resets one to the default) | signed in to the archive pages: the account's upload limits, the most one of its pushes may be estimated to cost. `400` for anything else, `401` signed out, `403` for a token |
| `GET /api/admin/budget?login=L` | | the operator token (`x-operator-token`, from `secrets/operator-token`): `login`, `budget_atto`, `budget_is_default`, `spent_atto`, `remaining_atto` |
| `POST /api/admin/budget` | `{login, budget_atto}` (`null`: the default) | the operator token: sets a user's or an organization's budget |
| `POST /api/admin/archive-now` | | the operator token: every archive is looked at now, and pull-request heads waiting for a batch are taken: `{ok, archives}` |

The archiver pays every write with its own wallet. No endpoint takes a key.

## Verifying it yourself

The archive pages recompute every object from verified bytes. The read API serves a
repository the archiver rebuilt from verified segments. A program that does not
trust the archiver can check everything itself:

1. Fetch `/manifest`.
2. Check the Ed25519 signature against the pinned key (`GET /api/info`,
   `archive_key.public_key`). It covers `"autonomi-forge/manifest/v1\0" || payload`,
   where `\0` is a zero byte and the payload is the base64-decoded `payload_b64`.
   The payload is the manifest described in
   [ARCHITECTURE.md](ARCHITECTURE.md#archive-format).
3. Check that `refs` and `manifest_sha256` (the SHA-256 of the payload) match it.
4. Download each segment's pieces and check each against the manifest's SHA-256.
5. Run `git bundle verify`, then `git bundle unbundle`.

## The hook protocol

Gitea runs three hook programs in every repository (installed by `scripts/forge.sh`
through Git's template directory):

| Hook | Does | Calls |
|---|---|---|
| `forge-server hook pre-receive` | the ref policy, then measures the push in Git's quarantine and asks for admission; fails closed | `POST /hooks/admission` |
| `forge-server hook reference-transaction` | (prepared phase) keeps what a ref is about to lose under `refs/retained/<oid>`; refuses a change past the ref limit or with a name the archive cannot store; fails closed | nothing |
| `forge-server hook post-receive` | settles the push's admission and asks for it to be archived now | `POST /hooks/settled` |

| Request | Body | Answer |
|---|---|---|
| `POST /hooks/admission` | `{repository: {id, path_name}, pusher, push_key, push_lines: [sha256 of each update line], needs: {new_bytes, max_object, max_commit, objects, refs_after, refs_before, ref_updates, commits, boundary, new_ref_bytes, tags, parents, walk_bytes}}` | `{ok, reason, estimate_atto, admission_id}`. The repository's name, owner and visibility are read from Gitea by id, never taken from the request. Decided one at a time; an accepted push reserves its cost. Amounts appear in `reason` only when `pusher` is the owner |
| `POST /hooks/settled` | `{repository: {id}, push_key, push_lines}` | the push was published: a new observation starts, and its reservation is released once it is archived |

`git push` shows the answer: `remote: autonomi-forge: archive: ...` when accepted,
or the refusal and what to do.

**Signatures.** Every `/hooks/*` request carries `x-forge-timestamp` (Unix seconds),
`x-forge-nonce` (32 lowercase hex characters) and `x-forge-signature`: hex
HMAC-SHA256, under the hook secret (`secrets/hook-secret`), of

```
autonomi-forge/hook/v2\n<path>\n<timestamp>\n<nonce>\n<body>
```

where `<path>` is the route, such as `/hooks/admission`. The archiver refuses (`401`)
a timestamp more than 300 seconds from its clock, a nonce it has seen (also across
restarts), and a signature made for another route. Bodies are at most 1 MiB.
forge-core's `hook_headers` builds the headers.

## Test endpoints

An archiver started with `AF_TEST_HOOKS=1 scripts/forge.sh start` (the local network
only) also serves `POST /api/debug/evict-caches`, which empties its caches so a test
can make it read from Autonomi again. It needs `X-Debug-Token`, a random token
written to `archiver/debug-token` at start. Never enable it on an instance others
use.
