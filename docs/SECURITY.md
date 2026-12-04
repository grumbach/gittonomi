# Security

## Reporting a vulnerability

Please report security problems privately to the repository's maintainers, for
example through the hosting platform's private vulnerability reporting. Do not open
a public issue for them.

Include what you found, how to reproduce it, and what it affects.

antforge is a working proof of concept, not a supported product (see the README's
*Experimental* notice). There is no commitment to answer a report or fix a problem,
and there are no security releases. It is meant to run on its owner's machine:
`./run.sh --local` against a local Autonomi test network paid with test tokens, or
`./run.sh --mainnet` against Autonomi's public network, paid from a wallet of the
owner's own ([MAINNET.md](MAINNET.md)).

## The security model

- **Gitea is the authority** for accounts, sessions, permissions, issues, pull
  requests and releases. The archiver never decides access itself: for every archive
  operation it asks Gitea, with the caller's own token, what the caller may do. Its
  pages sign users in through Gitea (OAuth2 with PKCE), and it never takes a
  password.
- **Everything stored on Autonomi is sealed.** Segments, manifests and release
  attachments are encrypted with XChaCha20-Poly1305 under a random key per archive,
  public repositories' included. Each sealed blob is bound to its archive and to the
  hash of its plaintext. Each archive's recovery record, which holds its key, is
  sealed under a key derived from the operator's recovery root.
- **A public zip is the one exception, and only on request.** Someone who can push
  to a *public* repository may publish its default branch's files as a public zip
  (the Archive tab's **Publish a zip**): anyone with its address can read it, for
  good. A repository admin may also tick **Publish a new zip automatically**: from
  then on, pushes to that repository publish the newest version's files with no
  further click, until it is unticked. Only a version archived while the repository
  was public is ever published, and only while it still is. The last word comes
  inside the paid write, once the wallet is ready and just before anything is sent:
  the zip's commit must be exactly the default branch that Gitea shows anyone, signed
  in or not, at that moment. So a zip never holds anything that was not public right
  then, whatever happened to the repository before. A version whose snapshot was taken
  while the archiver saw the repository private (a job's look, the reconciler's, a
  push's admission) is not even a candidate. Making the repository private turns the
  automatic publication off at the archiver's next look (an admin turns it on again),
  and unticking it stops one being prepared. A change during the upload itself (the
  seconds it takes) is not seen. Zips are `git archive` of that commit with `export-subst` off (the repository's
  other attributes, such as `export-ignore` or `ident`, still apply), at
  most the segment size limit, and are paid from the owner's budget.
- **Everything read is checked.** Manifests are signed (Ed25519) and verified at
  every read, by the archiver and by browsers. Every segment and piece is checked
  against the signed manifest. Autonomi nodes and WebRTC peers are trusted for
  availability only, never for integrity.
- **Hook requests are authenticated.** Gitea's hooks sign each request to the
  archiver (HMAC-SHA256 over a domain, the route, a timestamp, a single-use nonce
  and the body), and replays are refused. The archiver re-reads each repository
  from Gitea by id instead of trusting the request.
- **Gitea's webhooks cannot reach the archiver.** Only Gitea's hook programs call it,
  signed (above). Gitea's outgoing requests (webhooks) reach public hosts only
  (`[security] EGRESS_MODE = lax`, no non-public host allowed). Imports by URL and
  mirrors are disabled.
- **Secrets are local files**, mode 600, under the instance folder (`.local/forge/`
  or `.local/forge-mainnet/`), which Git ignores. [ARCHITECTURE.md](ARCHITECTURE.md#keys-and-secrets)
  lists each one and what its loss or theft means.
- **The recovery root reads every archive.** Keep it secret, and back it up with the
  recovery cards somewhere other than this machine
  ([OPERATIONS.md, Backups](OPERATIONS.md#backups)): without it and without the
  archiver's database, the archives cannot be read.

### Who trusts whom

| Actor | Trusted for | Not trusted for |
|---|---|---|
| Gitea | identity, permissions, repository identity and visibility, the content it serves the archiver | nothing it says is re-checked; a compromised Gitea is archived as it is |
| The archiver | issuing tickets, signing manifests, paying | browsers verify what it serves; a compromised archiver can sign anything and spend its wallet |
| Browsers | nothing | they trust the archive page's JavaScript as the archiver serves it, so a hostile archiver defeats their checks: use the command line to recover |
| Autonomi nodes, WebRTC peers | availability | integrity and confidentiality |

## Signing in and pushing without a password

`./run.sh` makes the first steps password-free. Both of these work for anything that
runs as you, which could read the instance's secrets anyway:

- **The sign-in link.** `scripts/signin.mjs` signs in to Gitea as the instance's admin
  itself, with the password read from its file, and hands that session to your
  browser once: through a random one-time address on 127.0.0.1, which ends after one
  visit or 10 minutes. `./run.sh` opens it from a file only you can read
  (`run/signin.html`), so the link is on no command line.
- **The credential helper.** `./run.sh` adds, in your global Git config, a credential
  helper for the forge's address alone (for example
  `credential.http://127.0.0.1:3300.helper`, after an empty entry so no other helper
  answers for it). It answers with the admin's login and a push token
  (`secrets/push-token`, scopes `write:repository` and `read:user`), whoever asks: on
  this machine, HTTP pushes to the forge go in as the admin.

Browsers do not isolate cookies by port: another program serving on this machine's
127.0.0.1 could set Gitea's or the archive's cookies. Run nothing untrusted on this
machine's loopback.

## The mainnet wallet

With `./run.sh --mainnet` the archiver pays with real tokens from a wallet of your
own. The key never reaches a command line, an environment a child process gets, a
log or a file other than `~/.antforge/mainnet-wallet.key` (`~/.gittonomi/` for a setup
from before the rename; mode 600, in a folder of mode 700, outside the checkout), and
that file is checked before every start. The
spend guard stops all payments after any payment that did not finish cleanly. Each
safeguard is in [MAINNET.md, What protects your funds](MAINNET.md#what-protects-your-funds).

What these do not protect against: anything running as you can read the key file,
and a compromised archiver can spend the wallet, since it must be able to pay. **Use
a new wallet that holds only what you are ready to spend.**

## Threats and mitigations

| Threat | Mitigation |
|---|---|
| Reading or changing an archive of a repository the caller cannot read or administer | Every read resolves the repository with the caller's own Gitea token and needs its `pull` permission; archive settings need `admin` and a sign-in to the archive pages; the archive id comes from the repository id Gitea returns; private archives answer `404` to others |
| Session fixation, open redirect or token leaks in the archive sign-in | PKCE (S256), a one-use state bound to the browser by an HttpOnly cookie, the exact registered callback, a one-use handoff code in the URL fragment traded within 60 s; return paths must be paths of the site |
| CSRF against the archive pages | No cookie authenticates an API call: every call carries a bearer session in a header; signaling checks `Origin` and takes the session in its first message; every request's `Host` must be the archiver's (DNS rebinding) |
| XSS through archived content | Every value is escaped; Markdown is escaped first, with only http(s), mailto and relative links; archived SVG is shown as text; file bytes are never rendered as HTML |
| Injection through hooks | The hook programs are Rust; every Git command takes its arguments as a vector, never through a shell; ref names are validated; Git runs with a cleared environment |
| Path traversal, restoring into the wrong repository | Hooks act only in `<root>/<owner>/<name>.git`; restores find each repository by its id in Gitea's database, build it in a staging directory and rename it into place, refusing an existing target |
| Tampered, rolled-back or equivocating manifests | Exact-byte signatures with a domain prefix, a pinned key, a strict parser; clients refuse a lower version, or the same version with another hash |
| Tampered segments or pieces (cache, node, peer) | Per-piece and per-segment SHA-256, `git bundle verify`, `git fsck` with Gitea's rules; a bad peer is banned; a bad cache file is moved aside and fetched again |
| History lost to a force-push or a deletion between two observations | The `reference-transaction` hook keeps what a ref is about to lose under `refs/retained/<oid>`; the archive stores it and a restore recreates it |
| A push the archive cannot store or nobody can pay for | Admission before any ref moves: size, ref, object and room limits, the owner's budget and upload limits, the wallet; fails closed |
| Spending someone else's money | The archiver pays only from the operator's wallet, charged to each owner's budget; no endpoint takes a key; budgets are set only with the operator token |
| Pull requests opened to spend an owner's budget | A change of pull-request heads alone waits for the owner's next push or an hour; pull-request heads take at most half the ref limit |
| A local copy silently standing in for Autonomi | The database keeps only addresses and hashes; reads must match them; with the caches cold and Autonomi unreachable, reads fail |
| An emptied or missing working copy archived as "every ref deleted" | A missing copy makes the fetch fail; an emptied one stops the archive instead |
| Private names in `/api/health` or in errors | Health reports counts and fixed reasons only; errors name no other user's figures |
| A draft release revealed through the archive | Draft attachments are listed only to callers who can write to the repository |
| Supply chain | Gitea pinned by version and SHA-256; Rust dependencies locked, the Autonomi crates pinned exactly; npm dependencies locked with integrity hashes |

## What it does not protect against

- **Secrets pushed by mistake stay forever.** Nothing is deleted on Autonomi, and
  by design a force-push does not remove a commit from the archive. Rotate the
  secret.
- **A freeze.** A server withholding newer manifests is not detected.
- **A swap within one fetch.** A visibility flip or two repositories' names swapped
  and swapped back within about a second of one fetch is not detected.
- **Memory exhaustion by hostile Git input.** Git can use unbounded memory while it
  indexes a hostile pack. Run the services under OS memory limits (for example
  cgroups) if others can push.
- **Metadata.** WebRTC shows peers each other's local addresses, and the archiver
  sees who fetches what.
- **No key rotation** for the archive signing key yet.
- **Gitea's own behaviour,** such as its SSH server telling a user with a key that
  a private repository exists, or forks of a private repository becoming public
  with it (the repository's settings page warns about the latter).

## Running it beyond loopback

Every service binds to 127.0.0.1 and speaks plain HTTP. Before letting others reach
an instance, even on a private network:

- put TLS in front of Gitea and the archiver;
- in `gitea/custom/conf/app.ini`, set `ROOT_URL` to the HTTPS address and
  `COOKIE_SECURE = true` under `[session]`;
- give the archiver its public origin and register its OAuth2 callback again in
  Gitea;
- run the services under OS memory limits;
- change the bootstrap admin's password (Gitea does not force it), then write the
  new one into `secrets/admin-password`, which `./run.sh` signs in with; keep
  registration closed unless you mean to open it;
- back up what [OPERATIONS.md, Backups](OPERATIONS.md#backups) lists.

## Dependencies

- **Gitea** is downloaded from `dl.gitea.com` and refused unless it matches the
  SHA-256 in `scripts/gitea.lock`.
- **Rust:** dependencies are locked in `Cargo.lock`, and the Autonomi crates are
  pinned to exact versions.
- **JavaScript:** the test tooling's npm dependencies are locked with integrity
  hashes. The archive pages (`web/`) have no dependencies; `web/inflate.js`
  translates zlib's `puff.c`, under the zlib license.

A dependency review of 2026-11-20 found no advisory affecting a direct dependency.
The Autonomi client stack pulls in packages with open advisories that cannot be
fixed in this repository:

| Package | Advisory | Reach | What would fix it |
|---|---|---|---|
| crypto-bigint 0.5.5 | RUSTSEC-2026-0387 (timing side channel) | EVM payment signing in the archiver | `k256` 0.14 through the Autonomi client's EVM library |
| heapless 0.7.17 | RUSTSEC-2026-0574 to 0582 (unsound APIs) | compiled in; the affected APIs are not called | `postcard` without default features in the Autonomi crates |
| lru 0.16.4 | RUSTSEC-2026-0253 (unsound with a panicking `Drop`) | compiled in; keys are hashes | `lru` 0.18 in the Autonomi crates |

Until they are fixed upstream, keep the paying wallet's balance small on any network
with real value.
