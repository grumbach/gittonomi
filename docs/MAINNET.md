# Running on Autonomi mainnet

`./run.sh --local` archives on a local Autonomi test network that pays with test
tokens. `./run.sh --mainnet` archives on **Autonomi's public network (mainnet)**
instead, paying with **real tokens from your own wallet**. This is experimental:
read this page before you put any money in.

On mainnet, every archive is still sealed (encrypted) before it is stored: the
network holds only encrypted bytes of it, and only your recovery root opens them. The
one exception is a public repository's files that someone publishes as a public zip
(the Archive tab's **Publish a zip**, or its automatic switch): those are stored in
clear, for anyone with their address. What is stored there stays there.

## Start it

1. **Make a new wallet** on Arbitrum One, for nothing else, and fund it with ANT (for
   storage) and a little ETH (for gas: the forge accepts a push only while the wallet
   holds at least 0.001 ETH).
2. **Run it:**

   ```bash
   ./run.sh --mainnet
   ```

   The first time, it asks for the wallet's secret key (64 hex characters, an
   optional `0x`) and does not show it as you paste it. It can also take the key
   from the `SECRET_KEY` environment variable, once. From a file holding a
   `SECRET_KEY=...` line, without the key reaching your shell's history:

   ```bash
   (set +xv; set -a; . /path/to/secret_key.env; ./run.sh --mainnet)
   ```

   It keeps the key in `~/.antforge/mainnet-wallet.key` (outside the checkout, mode
   600 in a folder of mode 700; see [Set up before the rename](#set-up-before-the-rename)
   for `~/.gittonomi`) and needs it no more after that. It shows the
   wallet's address and balances, starts the forge (Gitea on port 3400, the archive
   on 3480), and opens your browser on Gitea's *New repository* page, signed in.
3. **Create a repository and push to it.** Every push is paid from the wallet, and
   the `remote:` line says what it is estimated to cost.

`./run.sh stop --mainnet` stops it (plain `./run.sh stop` stops the local instance
too); `./run.sh --mainnet` starts it again, with the same wallet. To use another
wallet, stop it and move both the kept key (`~/.antforge/mainnet-wallet.key`, or
`~/.gittonomi/mainnet-wallet.key`) and `.local/forge-mainnet` aside first.

### Set up before the rename

antforge was called Gittonomi until December 2026. A mainnet setup made before then
keeps its key in `~/.gittonomi/mainnet-wallet.key`, and goes on working as it is:
while `~/.antforge` does not exist, `./run.sh` and `scripts/demo.sh` use
`~/.gittonomi` (and `~/.gittonomi/demo-backups`). Leave the key there: the instance
recorded its path when it was set up, and refuses to pay from a key elsewhere. The
archives, recovery cards and Autonomi addresses are unchanged.

**Back up** `recovery-root.key`, `archive-key.hex` and the `recovery/` folder, in
`.local/forge-mainnet/archiver/`, off this machine: with them, every repository can be
rebuilt from Autonomi alone ([Recover from zero](#recover-from-zero)).
[OPERATIONS.md, Backups](OPERATIONS.md#backups) lists everything worth backing up.

## Upload limits

Before the forge accepts a push, the archiver estimates what archiving it will cost,
in ANT and in gas. A push over its owner's **upload limits** is refused, and
`git push` says so, with the estimate, the limit and where to change it. The defaults
are **10 ANT and 0.01 ETH per push**: an ordinary push stays far below them, so only
a very large push, or prices spiking, is refused. Each account sets its own on the
archive's account page (`http://127.0.0.1:3480/#/account` on mainnet), or goes back
to the defaults there. Only an account can change its own limits, so an
organization's stay at the defaults.

The estimate uses the highest prices this forge has paid so far (before its first
payment, conservative built-in prices), so it is no guarantee: the limits bound what
a push is expected to cost, and the wallet bounds what it can cost.

## What protects your funds

1. **A wallet that holds only what you may spend.** The forge may spend everything
   the wallet holds: there is no floor. It pays only for storage, from that wallet
   alone, and never holds anyone else's key. The client library that pays (ant-core)
   grants Autonomi's payment vault an unlimited allowance over the wallet's tokens,
   as every Autonomi client does. So never use a wallet that holds other funds, and
   use one wallet per instance.
2. **Admission.** A push is accepted only if its estimate is within its owner's
   upload limits, the wallet holds that much, and at least 0.001 ETH of gas.
   Otherwise it is refused before Git accepts it, with what to do.
3. **A halt after any payment that did not finish cleanly.** Before every payment
   the archiver writes a marker, `archiver/spending-halted` in the instance, synced
   to disk. It removes the marker only when the write was stored, its cost measured,
   and what it stored saved in the archiver's database (until then, a retry would pay
   for it again). Anything else leaves it:
   - a write that failed or timed out, even one that seems to have paid nothing (a
     lagging node can hide a payment);
   - a write whose cost could not be measured, or during which the wallet's balance
     rose;
   - a result that could not be saved;
   - a crash, a kill, or a stop at any point between a payment and that save.

   The archiver's database commits each record to the disk itself before the marker
   goes, so a power cut cannot keep the marker's removal and lose the record. While
   the marker exists, the archiver pays for nothing, after any restart too, until you
   have checked the wallet's transactions and removed it. If the marker cannot be
   written or read, nothing is paid.
4. **Only the approved wallet pays.** The instance records the wallet's address, and
   the archiver refuses to start with a key file holding another one.
5. **The key is kept in one file, and shown nowhere.**
   - `./run.sh` refuses any argument that looks like a key, without echoing it.
   - A key from `SECRET_KEY` is written to its file at once, and the script then
     starts itself again without `SECRET_KEY` in its environment: no program it
     starts (Gitea, the archiver, Git) has it.
   - Before every start, the key file must be yours, a regular file (not a link) with
     a single name, mode 600 exactly, with no access list, the size of one key; on a
     local disk, in folders that only you or the system can change, all the way up;
     and outside every Git work tree, this checkout, and synced or removable folders
     (on macOS, `~/Desktop` and `~/Documents` too, which iCloud may sync).
     `./run.sh` and `scripts/forge.sh` check that without reading it.
   - Only the Rust tools read it. They check the file again, turn core dumps off
     first, and never put the key on a command line, print it or log it. On mainnet
     the archiver's log filter is fixed, whatever `RUST_LOG` says, the network and
     payment libraries do not log at all, and the errors the archiver reports have
     every long run of hex digits elided. Only the wallet's public address is shown.

## What these do not protect against

- **A payment repeated after a halt.** If the archiver stops between a payment and
  saving what that payment stored, the marker halts spending. The payment library
  keeps no record of it across a restart: once you remove the marker, the next start
  pays for that write again.
- **A payment sent twice inside one write.** When the payment network's node is
  slow, the payment library can send a payment again with a new transaction. If the
  write then succeeds, nothing halts. The wallet's balance bounds this.
- **A write that pays and then fails** is not refunded: its chunks were paid for and
  not stored. The halt stops anything more from being spent.
- **Prices move.** Quotes for the same size can differ by two or three times from one
  hour to the next. The upload limits refuse a push expected to cost more than they
  say; beyond them, the wallet's balance bounds what is spent.
- **Permanence.** What is stored on mainnet stays there. It is sealed, so it cannot
  be read without your recovery root, but it cannot be deleted either. Every push is
  archived, with every branch and tag. A public zip (the Archive tab's **Publish a
  zip**, public repositories only) is the exception: anyone with its address can
  download it, at `https://try.autonomi.com/#ADDRESS`, for good.
- **The key in memory.** The archiver holds the key while it runs. Core dumps are
  off for every process that reads it (on Linux the process is also made not
  dumpable).
- **`SECRET_KEY` in your shell.** A key typed on a command line
  (`SECRET_KEY=... ./run.sh`) is in your shell's history; one you `export` stays in
  that shell, and in every program started from it, until you `unset SECRET_KEY`.
  Pasting it when `./run.sh` asks avoids both.
- **Whatever else runs as you.** Another program of your user can read the key file,
  the forge's push token and admin password. Use a machine you trust, and a wallet
  that holds only what you may spend.

## Recover from zero

On any machine with Git, Node.js, Rust and a C toolchain
([GUIDE.md, Requirements](GUIDE.md#requirements): the script builds `forge-cli`),
from a clone of the antforge code and your backup alone (no wallet, no Gitea, no
archiver database):

```bash
scripts/mainnet-recover.sh --kit /path/to/backup [--dest DIR]
```

The backup is a folder holding the `recovery-root.key` and the `recovery/` folder you
copied from `.local/forge-mainnet/archiver/` (a folder named `cards/` instead of
`recovery/` works too). For each recovery card, the script reads the archive back
from mainnet, which costs nothing, opens it with the recovery root, rebuilds the
repository and checks it with `git fsck`. It ends with `RECOVERY DONE`, or names what
failed.

The repositories land in `--dest`, by default `.local/recovered-<time>/`: one bare
repository per archive, `<owner>__<name>.<id>.git`, with every archived branch, tag
and note and the retained history under `refs/retained/*`. Its release attachments
are beside it, in `<owner>__<name>.<id>.git.attachments/` (named by UUID, with an
`index.json`).

To bring a repository back into a forge, create an empty repository there and push
the recovered one to it, its retained history as tags, as
[OPERATIONS.md](OPERATIONS.md#moving-a-repositorys-history-into-a-new-repository)
shows; then upload the release attachments again. A forge on mainnet pays to archive
it again. With a backup of Gitea's database too, a whole instance can be rebuilt
([OPERATIONS.md](OPERATIONS.md#everything-is-lost-including-giteas-database)).

## If spending halts

`./run.sh status` shows `SPENDING HALTED` and why (a payment merely under way shows as
such instead). Look at the archiver's log (`.local/forge-mainnet/logs/archiver.log`)
and at the wallet's transactions on Arbitrum One. Once you understand what happened:
stop the instance (`./run.sh stop --mainnet`: a running archiver keeps its own halt
until it restarts), move `.local/forge-mainnet/archiver/spending-halted` to the Trash,
and start it again (`./run.sh --mainnet`); it then pays again. Do not add funds to the
wallet while the archiver runs: a deposit can hide part of what a write cost, and a
deposit between writes is there to be spent.

## Under the hood

`./run.sh --mainnet` runs `scripts/forge.sh` with `AF_HOME=.local/forge-mainnet`,
`AF_NETWORK=mainnet`, the ports 3400, 3422 and 3480,
`AF_WALLET_KEY_FILE=~/.antforge/mainnet-wallet.key` (`~/.gittonomi/` for a
[setup from before the rename](#set-up-before-the-rename)), `AF_WALLET_ADDRESS` (the
wallet's public address, read from the key), and, when it first sets the instance
up, floors of 0 (`AF_SPEND_MIN_TOKENS_ATTO`, `AF_SPEND_MIN_GAS_WEI`: the balances at
or below which nothing is paid). They are recorded in the instance's `forge.env`; a
different value in the environment later is refused. To set a floor, stop the
instance (`./run.sh stop --mainnet`) and edit both lines in
`.local/forge-mainnet/forge.env`: `./run.sh --mainnet` then keeps them.

- Keep registration closed: every account's pushes are paid from the wallet. The
  admin (`forge-admin`) has no budget limit; any other account's sponsored budget is
  10 ANT by default.
- `reset`, `restore`, `prove-restore` and `start --new-network` are refused on
  mainnet: recover with `scripts/mainnet-recover.sh`.
- The archiver waits up to 600 s to start (connecting to mainnet sends nothing), and
  a write may run up to 600 s before it times out.

The Rust tools underneath are free to run on their own:

- `forge-cli wallet --mainnet --wallet-key-file F`: the wallet's address and balances;
- `forge-cli quote --mainnet --file F`: live quotes for storing a file;
- `forge-cli recover --mainnet --card C --recovery-key R --dest D`: one archive back;
- `forge-cli download --mainnet --address A --out F`: a public file, such as a public
  zip, by its address.
