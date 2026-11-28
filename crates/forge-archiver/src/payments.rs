//! Who pays for archiving, and push admission.
//!
//! Every push is archived (the forge is a proxy with a disposable
//! copy). Writes to Autonomi cost payment tokens and gas. They are charged to
//! the repository's owner's **sponsored budget**: the archiver's own wallet
//! (the operator's) pays, up to a budget per account (the archiver's default,
//! or one an admin set). The archiver never holds, moves or pays with anyone
//! else's key.
//!
//! Every write's real cost (balance differences of the paying wallet, see
//! `forge_core::store::Paid`) is recorded in `archive.db` (metadata) and shown
//! to the owner. Before the forge accepts a push it asks [`decide`]: a push the
//! archive could not store (an object over the per-object limit, an archive
//! that is full) or the owner could not pay for is refused, so nothing is ever
//! accepted that would stay unarchived.

use forge_archive::pipeline::HEADER_LINE_BYTES;
use forge_core::manifest::PIECE_SIZE;
use serde::Serialize;

/// Largest single object a push may bring: a segment holds at least one whole
/// object (the archive rebuilds objects without deltas over 16 MiB), and a
/// segment is at most 64 MiB, so a 32 MiB object always fits with room for
/// the rest of its commit.
pub const MAX_OBJECT_BYTES: u64 = 32 * 1024 * 1024;

/// Bytes added to a push's estimate for the manifest and the Pointer update.
pub const MANIFEST_OVERHEAD_BYTES: u64 = 16 * 1024;

/// Most objects one push may bring (bounds the forge's measuring and the
/// archiver's segment building).
pub const MAX_PUSH_OBJECTS: u64 = 500_000;

/// Most branches and tags a repository may hold (the manifest's limit).
pub const MAX_REFS: u64 = 10_000;

/// Most of [`MAX_REFS`] pull-request heads may take: Gitea writes one for
/// every pull request anyone who can read the repository opens, and they
/// never leave the other half to branches, tags and notes.
pub const MAX_PULL_REFS: u64 = MAX_REFS / 2;

/// Gas the archiver's wallet must hold at least for a push (0.001 ETH; more
/// once a write's gas is observed), besides tokens: its payment transactions
/// need it.
pub const MIN_GAS_WEI: u128 = 1_000_000_000_000_000;

/// One token in atto (and one ETH in wei).
pub const UNIT: u128 = 1_000_000_000_000_000_000;

/// A sponsored budget with no limit (set for the operator's own account):
/// the wallet's balance and the upload limits are then the only bounds.
pub const NO_BUDGET_LIMIT: u128 = u128::MAX;

/// Default upload limit in tokens: the most one push may be estimated to
/// cost. High enough for any ordinary push at usual prices; a push over it
/// (a very large one, or prices spiking) is refused until the owner raises
/// it on the archive's account page.
pub const DEFAULT_PUSH_LIMIT_ATTO: u128 = 10 * UNIT;

/// Default upload limit in gas: the most one push may be estimated to cost in
/// gas (0.01 ETH).
pub const DEFAULT_PUSH_LIMIT_GAS_WEI: u128 = UNIT / 100;

/// An account's upload limits: the most one of its pushes may be estimated
/// to cost, in tokens and in gas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushLimits {
    /// Tokens (atto).
    pub max_atto: u128,
    /// Gas (wei).
    pub max_gas_wei: u128,
}

impl Default for PushLimits {
    fn default() -> Self {
        Self {
            max_atto: DEFAULT_PUSH_LIMIT_ATTO,
            max_gas_wei: DEFAULT_PUSH_LIMIT_GAS_WEI,
        }
    }
}

/// How a write was paid: recorded with every payment and reservation (the
/// `paid_by` column and API field). There is one payer, the archiver's own
/// wallet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaidBy {
    /// The archiver's wallet, charged to the owner's sponsored budget.
    Sponsor,
}

impl PaidBy {
    /// Database and API name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Sponsor => "sponsor",
        }
    }

    /// Parse a stored name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "sponsor" => Some(Self::Sponsor),
            _ => None,
        }
    }
}

/// One recorded write (a row of `payments`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRow {
    /// Unix seconds.
    pub at: u64,
    /// The account charged: the repository's owner.
    pub login: String,
    /// The archive written to.
    pub archive_id: String,
    /// The version this write belongs to.
    pub version: Option<u64>,
    /// `segment`, `manifest` or `pointer`.
    pub what: String,
    /// Bytes written (before Autonomi's own encryption).
    pub bytes: u64,
    /// Payment tokens spent (atto).
    pub storage_atto: u128,
    /// Gas spent (wei).
    pub gas_wei: u128,
    /// Who paid.
    pub paid_by: PaidBy,
    /// The paying wallet's address.
    pub wallet: Option<String>,
    /// `started` (the write is under way), `done`, `failed` (what it paid
    /// before failing is recorded) or `interrupted` (the archiver stopped
    /// during it).
    pub status: String,
    /// Whether the amounts were measured; otherwise they are the estimate
    /// made when the write started (the balances could not be read after it,
    /// or the archiver stopped during it): counted, never taken as zero.
    pub measured: bool,
}

/// What a push needs, as the forge measured it in `pre-receive` (zeros for
/// what it did not measure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PushNeeds {
    /// Sum of the sizes of the objects the push brings (uncompressed).
    pub new_bytes: u64,
    /// The largest of them.
    pub max_object: u64,
    /// The largest bound one commit brings (with the bound of its new tags),
    /// counted as the splitter counts a part (`forge_archive::pipeline::
    /// bytes_bound`: per-object and header allowances included): a commit is
    /// the smallest part a change can be split into, so it must fit one
    /// segment.
    pub max_commit: u64,
    /// How many objects it brings.
    pub objects: u64,
    /// Branches and tags the repository will hold after it.
    pub refs_after: u64,
    /// Archived refs the repository held before it (0: its first content).
    pub refs_before: u64,
    /// Ref updates it makes that are not deletions (each a new tip, and
    /// perhaps a rewound one kept).
    pub ref_updates: u64,
    /// Commits it brings.
    pub commits: u64,
    /// Existing commits its new commits stand on (Git's boundary: the
    /// segment's prerequisites).
    pub boundary: u64,
    /// Bytes its new refs take in the manifest's JSON, escaping included
    /// (measured by the forge from their names).
    pub new_ref_bytes: u64,
    /// New annotated tag objects it brings (each may become a tip of a part
    /// when a chain of tags is split).
    pub tags: u64,
    /// Parent links of its new commits (each may become a prerequisite line
    /// of a part's bundle when the change is split).
    pub parents: u64,
    /// Bytes the forge's walk of its new commits printed: what it adds to
    /// the splitter's walk of the archive's accepted changes.
    pub walk_bytes: u64,
}

/// Bytes a manifest's JSON takes per object id listed (a tip or a
/// prerequisite: 40 hex digits, quotes and a comma).
pub const MANIFEST_OID_BYTES: u64 = 48;

/// Bytes a manifest's JSON takes per segment besides its tips,
/// prerequisites and piece hashes (hashes, sizes, address), and per version.
pub const MANIFEST_SEGMENT_BYTES: u64 = 1024;

/// Bytes per piece hash listed for a segment.
pub const MANIFEST_PIECE_BYTES: u64 = 72;

/// The piece size segments are cut into (`forge_core::manifest::PIECE_SIZE`).
pub const MANIFEST_PIECE_SIZE: u64 = PIECE_SIZE as u64;

/// Room kept below the manifest payload limit.
pub const MANIFEST_MARGIN_BYTES: u64 = 64 * 1024;

/// The most a change can add to its archive's manifest: a segment for each
/// version it is split into (with its piece hashes), its tips (each update's
/// new value and the rewound value kept), its prerequisites (the boundary),
/// and what its parts may list when it is split (also when pushes accepted
/// apart are split together): a tip per commit (a part's heads) and per tag,
/// and a prerequisite per parent link and per tag (each part lists the
/// parents of its commits it does not hold: an archived parent shared by
/// commits in several parts is listed by each), and its new refs as the
/// forge measured their JSON.
#[must_use]
pub fn manifest_growth(needs: PushNeeds, work: Work) -> u64 {
    let versions = u64::try_from(versions(work)).unwrap_or(u64::MAX);
    let pieces = archive_bound(needs)
        .div_ceil(MANIFEST_PIECE_SIZE)
        .saturating_add(versions);
    // Pushes accepted one by one can be archived together and split: any
    // push's commits may become the heads (tips) and prerequisites of a part.
    let split = needs
        .commits
        .saturating_add(needs.parents)
        .saturating_add(needs.tags.saturating_mul(2));
    let oids = needs
        .ref_updates
        .saturating_mul(2)
        .saturating_add(needs.boundary)
        .saturating_add(split);
    versions
        .saturating_mul(MANIFEST_SEGMENT_BYTES)
        .saturating_add(pieces.saturating_mul(MANIFEST_PIECE_BYTES))
        .saturating_add(oids.saturating_mul(MANIFEST_OID_BYTES))
        .saturating_add(needs.new_ref_bytes)
}

/// The most bytes the objects of `needs` can take in a pack (a segment, or
/// the archiver's fetch): their uncompressed size with zlib's worst-case
/// growth (`deflateBound`: `n/4096 + n/16384 + 13` and the 6-byte wrapper,
/// bounded by `n/2048` and 64 bytes per object, entry header included) and
/// the pack's header and trailer: the same bound as the pipeline's
/// `bytes_bound`. Deltas only make it smaller.
#[must_use]
pub fn pack_bound(needs: PushNeeds) -> u64 {
    needs
        .new_bytes
        .saturating_add(needs.new_bytes / 2048)
        .saturating_add(needs.objects.saturating_mul(64))
        .saturating_add(1024)
}

/// The most bytes the segments archiving `needs` can take in all: its pack
/// bound ([`pack_bound`]) and the bundle header lines its parts may carry, as
/// the splitter counts them (a tip line for each commit and tag, and a
/// prerequisite line for each parent link; the refs it updates as tips).
/// What the archival work (parts, versions, chunks) is sized from; the fetch
/// itself is a pack, sized by [`pack_bound`].
#[must_use]
pub fn archive_bound(needs: PushNeeds) -> u64 {
    let lines = needs
        .commits
        .saturating_add(needs.parents)
        .saturating_add(needs.tags)
        .saturating_add(needs.ref_updates);
    pack_bound(needs).saturating_add(lines.saturating_mul(HEADER_LINE_BYTES))
}

/// Interim versions a change of `pack` bytes may be split into at most, with
/// segments of at most `cap`: the splitter takes the largest leading part that
/// fits (of the commits, then of the tag objects), so two consecutive parts
/// together exceed `cap`, and `k` parts need more than `floor(k / 2) * cap`
/// bytes: `floor(2 * pack / cap) + 1` parts, and one more where the commits
/// end and the tags begin; all but the last an interim version.
#[must_use]
pub fn interim_bound(pack: u64, cap: u64) -> u64 {
    if cap == 0 || pack <= cap {
        return 0;
    }
    (pack.saturating_mul(2) / cap).saturating_add(1)
}

/// Segments a manifest may list (the manifest limit).
pub const MAX_SEGMENTS_LISTED: u64 = 256;

/// The most history (bytes, segments' sizes) an archive can hold so that,
/// with every segment at most `cap`, it always fits [`MAX_SEGMENTS_LISTED`]
/// segments: once no two adjacent segments fit one together, `k` segments
/// hold more than `floor(k / 2) * cap`, so below `127 * cap` there is always
/// a pair to compact into one and room to append the next segment.
#[must_use]
pub fn history_capacity(cap: u64) -> u64 {
    cap.saturating_mul((MAX_SEGMENTS_LISTED - 2) / 2)
}

/// Archive work a push sets off besides its own segment, manifest and
/// Pointer, and the archive's room for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Work {
    /// Checkpoints or compactions it may set off (its segments would take the
    /// list, with those of accepted pushes not archived yet, past the target):
    /// each a version rewriting at most `checkpoint_bytes`.
    pub compactions: u64,
    /// The most one checkpoint or compaction rewrites: the whole history when
    /// it fits a segment (a checkpoint), else a segment's worth (a compaction).
    pub checkpoint_bytes: u64,
    /// Interim versions (each a manifest and a Pointer) a change over the
    /// segment cap is split into at most, besides the final one
    /// ([`interim_bound`]).
    pub interim_versions: u64,
    /// The largest segment the archiver builds (bytes); 0: not checked.
    pub segment_cap: u64,
    /// Bytes the archiver's copy of the repository (its mirror) can still
    /// fetch, after what accepted pushes not yet archived will bring; `None`:
    /// not checked.
    pub mirror_room: Option<u64>,
    /// History (bytes) the archive can still take ([`history_capacity`] less
    /// its segments and what accepted pushes will add); `None`: not checked.
    pub history_room: Option<u64>,
    /// Bytes its manifest can still grow by (the payload limit less its size,
    /// the margin and what accepted pushes may add); `None`: not checked.
    pub manifest_room: Option<u64>,
    /// Bytes of the sealed recovery record each version stores before its
    /// Pointer update (a sealed archive with a recovery root:
    /// [`record_bytes`]); 0: no record.
    pub record_bytes: u64,
}

/// The most release attachments one archive stores (bounds its recovery
/// record).
pub const MAX_ARTIFACTS: u64 = 10_000;

/// The most bytes of each name (tag, release, file) a recovery record keeps
/// for an attachment: names are cut there (they only describe it; the UUID
/// and hashes identify it), so the record's size is bounded.
pub const RECORD_NAME_BYTES: usize = 255;

/// What a recovery record listing `segments` segments and `artifacts`
/// attachments takes, with margin: 2 KiB per segment (hashes and a datamap),
/// 3 KiB per attachment (three names of [`RECORD_NAME_BYTES`], even with
/// every byte escaped, its hashes, UUID and datamap), 4 KiB besides.
#[must_use]
pub fn record_bytes(segments: u64, artifacts: u64) -> u64 {
    4096u64
        .saturating_add(segments.saturating_mul(2048))
        .saturating_add(artifacts.min(MAX_ARTIFACTS).saturating_mul(3072))
}

/// Room kept in a segment for the bundle's header and pack overhead: one
/// commit's new objects (uncompressed) plus this must fit the segment cap.
pub const SEGMENT_OVERHEAD_BYTES: u64 = 1024 * 1024;

/// The owner's means, as known when the push arrives: what is left of their
/// sponsored budget, and the archiver's wallet (which pays), the reservations
/// of accepted pushes not archived yet deducted (per account for the budget,
/// whoever reserved them for the wallet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Means {
    /// Budget minus what the sponsor paid for this account and reserved.
    pub remaining_atto: u128,
    /// Of the budget not yet spent, what pushes accepted but not yet
    /// settled hold (their estimates, released once each is archived):
    /// `remaining_atto + held_atto` is what is free once they settle.
    pub held_atto: u128,
    /// The archiver's own wallet's tokens (it pays).
    pub wallet_atto: u128,
    /// Its gas.
    pub wallet_gas_wei: u128,
}

/// The forge's question about one push, answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    /// Accept the push.
    pub ok: bool,
    /// Why not (shown to the pusher by `git push`), or what will pay.
    pub reason: String,
    /// Estimated cost of archiving it (atto); `None` when no estimate was
    /// made (refused before it).
    pub estimate_atto: Option<String>,
    /// The estimate, reserved when accepted (atto).
    #[serde(skip)]
    pub need_atto: u128,
    /// The gas reserved when accepted (wei).
    #[serde(skip)]
    pub need_gas_wei: u128,
    /// The reservation of an accepted change, for the forge to settle once
    /// the change is published (or abandoned).
    pub admission_id: Option<i64>,
    /// The archiver must wake its worker (a cold mirror to rehydrate).
    #[serde(skip)]
    pub wake: bool,
    /// Refused only because pushes accepted but not yet settled hold the
    /// budget: admission waits for them before answering.
    #[serde(skip)]
    pub held_only: bool,
}

impl Decision {
    /// A refusal made before any estimate.
    #[must_use]
    pub fn refused(reason: String) -> Self {
        Self {
            ok: false,
            reason,
            estimate_atto: None,
            need_atto: 0,
            need_gas_wei: 0,
            admission_id: None,
            wake: false,
            held_only: false,
        }
    }
}

/// Largest chunk self-encryption makes (`self_encryption::MAX_CHUNK_SIZE`
/// of the pinned version: 4 MiB less 4 KiB).
pub const CHUNK_BYTES: u64 = 4_190_208;

/// Bytes a private write adds before it is uploaded (sealing: nonce, tag and
/// framing), rounded up.
pub const SEAL_OVERHEAD_BYTES: u64 = 1024;

/// The fewest chunks a write of `bytes` is split into (at least 3): used to
/// learn a per-chunk price from a write's cost, so the price is never
/// underestimated.
#[must_use]
pub fn chunks(bytes: u64) -> u64 {
    bytes.div_ceil(CHUNK_BYTES).max(3)
}

/// The most chunks Autonomi charges for a write of `bytes`: its data chunks
/// (sealing overhead included) and one more, the public datamap (a private
/// write keeps its datamap locally, so this counts one too many there).
#[must_use]
pub fn chunks_paid(bytes: u64) -> u64 {
    chunks(bytes.saturating_add(SEAL_OVERHEAD_BYTES)).saturating_add(1)
}

/// Prices observed on this archiver's paid writes: Autonomi charges per chunk
/// (measured on the devnet: a 4.6 KB manifest costs what a 2 MB segment
/// costs), and a Pointer update has its own price. The highest seen of each,
/// so a rising price is not underestimated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Observed {
    /// Highest storage price per chunk (atto) of a content write.
    pub chunk_atto: u128,
    /// Highest storage price of a Pointer update (atto).
    pub pointer_atto: u128,
    /// Highest gas of one write (wei).
    pub gas_write_wei: u128,
}

impl Observed {
    /// Fold one recorded write in.
    #[must_use]
    pub fn with(self, p: &PaymentRow) -> Self {
        let gas_write_wei = self.gas_write_wei.max(p.gas_wei);
        if p.what == "pointer" {
            Self {
                pointer_atto: self.pointer_atto.max(p.storage_atto),
                gas_write_wei,
                ..self
            }
        } else {
            let per = p.storage_atto / u128::from(chunks(p.bytes));
            Self {
                chunk_atto: self.chunk_atto.max(per),
                gas_write_wei,
                ..self
            }
        }
    }

    /// Whether anything was observed (before the first paid write, nothing).
    #[must_use]
    pub fn known(&self) -> bool {
        self.chunk_atto > 0
    }

    /// The observed prices, each one not observed yet replaced by its
    /// [`BOOTSTRAP`] price (a chunk price known does not make the Pointer's
    /// free).
    #[must_use]
    pub fn or_bootstrap(self) -> Self {
        let pick = |seen: u128, boot: u128| if seen > 0 { seen } else { boot };
        Self {
            chunk_atto: pick(self.chunk_atto, BOOTSTRAP.chunk_atto),
            pointer_atto: pick(self.pointer_atto, BOOTSTRAP.pointer_atto),
            gas_write_wei: self.gas_write_wei,
        }
    }
}

/// Prices assumed before this archiver observed any (its first writes): four
/// times the devnet's measured prices (0.015625 ANT a chunk, 0.01171875 ANT a
/// Pointer update), so the first pushes reserve more than they cost, never
/// nothing. Replaced by the observed high-water marks after the first paid
/// write.
pub const BOOTSTRAP: Observed = Observed {
    chunk_atto: 62_500_000_000_000_000,
    pointer_atto: 46_875_000_000_000_000,
    gas_write_wei: 0,
};

/// The devnet's measured prices (a quarter of [`BOOTSTRAP`]): a known price
/// is never used below them. A price is learned as a write's cost over its
/// chunks, and a write that paid for only some of them (a retry after a
/// failure, chunks already stored) teaches a price below the real one: with
/// this floor, an estimate never drops below what a fresh write costs on the
/// devnet. Rises are still learned (the marks are high-water).
pub const DEVNET_PRICE_FLOOR: Observed = Observed {
    chunk_atto: BOOTSTRAP.chunk_atto / 4,
    pointer_atto: BOOTSTRAP.pointer_atto / 4,
    gas_write_wei: 0,
};

/// Versions a push writes: its own, the interim ones it may be split into,
/// and those of the checkpoints or compactions it may set off.
fn versions(work: Work) -> u128 {
    u128::from(work.interim_versions) + 1 + u128::from(work.compactions)
}

/// Estimated storage cost of archiving `needs` and the `work` it sets off, at
/// the observed prices ([`BOOTSTRAP`] before any): its segments (the pack
/// bound in chunks, and three more chunks for each extra segment), a
/// checkpoint rewriting the history, and a manifest, a Pointer update and (for
/// a sealed archive) a recovery record for every version.
#[must_use]
pub fn estimate(needs: PushNeeds, work: Work, observed: Observed) -> u128 {
    let o = observed.or_bootstrap();
    let segment_chunks = if needs.new_bytes == 0 && needs.objects == 0 {
        0
    } else {
        chunks_paid(archive_bound(needs))
            .saturating_add(work.interim_versions.saturating_mul(chunks_paid(0)))
    };
    let checkpoint_chunks = if work.compactions == 0 {
        0
    } else {
        chunks_paid(work.checkpoint_bytes).saturating_mul(work.compactions)
    };
    let manifest_chunks = u128::from(chunks_paid(MANIFEST_OVERHEAD_BYTES));
    let record_chunks = if work.record_bytes == 0 {
        0
    } else {
        u128::from(chunks_paid(work.record_bytes))
    };
    let all_chunks = u128::from(segment_chunks.saturating_add(checkpoint_chunks)).saturating_add(
        manifest_chunks
            .saturating_add(record_chunks)
            .saturating_mul(versions(work)),
    );
    o.chunk_atto
        .saturating_mul(all_chunks)
        .saturating_add(o.pointer_atto.saturating_mul(versions(work)))
}

/// Gas the writes `work` sets off need: the highest gas of one write
/// observed (payment vault approvals included), for each of them (a segment,
/// a manifest and a Pointer per version, and the checkpoint) and one more (a
/// payment vault approval), and at least [`MIN_GAS_WEI`]. Each write is let
/// through with the gas of one write left (or [`MIN_GAS_WEI`] before any gas
/// was seen): what admission requires covers the last.
#[must_use]
pub fn gas_needed(work: Work, observed: Observed) -> u128 {
    gas_estimate(work, observed).max(MIN_GAS_WEI)
}

/// Gas the writes `work` sets off are estimated to cost: the highest gas of
/// one write observed, for each of them and a payment vault approval. 0
/// before any gas was observed (not known yet).
#[must_use]
pub fn gas_estimate(work: Work, observed: Observed) -> u128 {
    let writes = (3 + u128::from(work.record_bytes > 0)) * versions(work) + 1;
    observed.gas_write_wei.saturating_mul(writes)
}

/// The upload limit a push estimated at `need_atto` tokens and `gas_wei` gas
/// breaks, in words for the pusher, `None` if it breaks none. The owner
/// (`show_amounts`) is told the figures and where the limits are raised
/// (`account_page`); a collaborator is told to ask the owner.
#[must_use]
pub fn over_push_limits(
    owner: &str,
    need_atto: u128,
    gas_wei: u128,
    limits: PushLimits,
    show_amounts: bool,
    account_page: &str,
) -> Option<String> {
    let (what, need, max, unit) = if need_atto > limits.max_atto {
        ("tokens", need_atto, limits.max_atto, "ANT")
    } else if gas_wei > limits.max_gas_wei {
        ("gas", gas_wei, limits.max_gas_wei, "ETH")
    } else {
        return None;
    };
    let page = if account_page.is_empty() {
        "the archive's account page".to_string()
    } else {
        format!("the archive's account page, {account_page}")
    };
    Some(if show_amounts {
        format!(
            "this push is estimated at {} in {what}, over your upload limit of {} per push. Raise the limit on {page}, then push again; or push in smaller parts (or later, if prices on the network are high right now)",
            tokens(need, unit),
            tokens(max, unit)
        )
    } else {
        // The archiver cannot tell a person from an organization here, and
        // only a person signs in to set limits: the words hold for both.
        format!(
            "this push is estimated over the upload limit per push for {owner}'s repositories: push in smaller parts, or later if prices on the network are high right now; if {owner} is a person rather than an organization, they can raise the limit on {page}"
        )
    })
}

/// The first limit `needs` breaks, in words for the pusher.
#[must_use]
pub fn over_limits(needs: PushNeeds, work: Work) -> Option<String> {
    let mib = |b: u64| b.div_ceil(1024 * 1024);
    if needs.max_object > MAX_OBJECT_BYTES {
        return Some(format!(
            "a file in this push is {} MiB; the archive stores files up to {} MiB",
            mib(needs.max_object),
            MAX_OBJECT_BYTES / (1024 * 1024)
        ));
    }
    let cap = work.segment_cap;
    if cap > 0 && needs.max_commit.saturating_add(SEGMENT_OVERHEAD_BYTES) > cap {
        return Some(format!(
            "one commit in this push brings {} MiB of new content; the archive stores at most {} MiB per commit (split it into smaller commits)",
            mib(needs.max_commit),
            cap.saturating_sub(SEGMENT_OVERHEAD_BYTES) / (1024 * 1024)
        ));
    }
    if needs.objects > MAX_PUSH_OBJECTS {
        return Some(format!(
            "this push brings {} objects; the archive takes at most {MAX_PUSH_OBJECTS} per push (push in parts)",
            needs.objects
        ));
    }
    if needs.refs_after > MAX_REFS {
        return Some(format!(
            "the repository would have {} branches and tags; the archive holds at most {MAX_REFS}",
            needs.refs_after
        ));
    }
    if let Some(room) = work.mirror_room {
        if pack_bound(needs) > room {
            return Some(format!(
                "the archiver's copy of this repository has room for {} MiB more and this push may need up to {} MiB",
                room / (1024 * 1024),
                mib(pack_bound(needs))
            ));
        }
    }
    if let Some(room) = work.history_room {
        if pack_bound(needs) > room {
            return Some(format!(
                "the archive of this repository is full: it can take {} MiB more history and this push may bring up to {} MiB",
                room / (1024 * 1024),
                mib(pack_bound(needs))
            ));
        }
    }
    if let Some(room) = work.manifest_room {
        let growth = manifest_growth(needs, work);
        if growth > room {
            return Some(format!(
                "the archive of this repository is full: its manifest can grow by {} KiB more and this push may add up to {} KiB (it lists every archived tip; an operator must start a new archive)",
                room / 1024,
                growth.div_ceil(1024)
            ));
        }
    }
    None
}

/// `atto` as tokens for people, with up to 6 decimals: "0.0012 ANT".
#[must_use]
pub fn tokens(atto: u128, unit: &str) -> String {
    let whole = atto / UNIT;
    let frac = atto % UNIT;
    let micro = frac / 1_000_000_000_000; // 6 decimals
    if micro == 0 && frac > 0 {
        return format!("{whole}.000000… {unit}");
    }
    let text = format!("{whole}.{micro:06}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed} {unit}")
}

/// Accept or refuse a push for `owner`: the limits and the archive's room,
/// then the owner's means against the estimate and its gas (the budget, and
/// the archiver's wallet's tokens and gas). Amounts (budget left, balances)
/// are named only when `show_amounts` (the pusher is the owner): a
/// collaborator learns why, not the owner's figures.
#[must_use]
pub fn decide(
    owner: &str,
    needs: PushNeeds,
    archive_full: Option<String>,
    means: Means,
    observed: Observed,
    work: Work,
    show_amounts: bool,
) -> Decision {
    let need = estimate(needs, work, observed).max(1);
    let gas = gas_needed(work, observed);
    let shown = tokens(need, "ANT");
    let answer = |ok: bool, reason: String| Decision {
        ok,
        reason,
        estimate_atto: Some(need.to_string()),
        need_atto: need,
        need_gas_wei: gas,
        admission_id: None,
        wake: false,
        held_only: false,
    };
    let amount = |text: String| {
        if show_amounts {
            format!(" ({text})")
        } else {
            String::new()
        }
    };
    if let Some(why) = over_limits(needs, work) {
        return answer(false, why);
    }
    if let Some(why) = archive_full {
        return answer(
            false,
            format!("the archive of this repository is full: {why}"),
        );
    }
    let Means {
        remaining_atto,
        held_atto,
        wallet_atto,
        wallet_gas_wei,
    } = means;
    if wallet_atto < need || wallet_gas_wei < gas {
        return answer(
            false,
            format!(
                "the forge's wallet cannot pay for this push{}: its operator must fund it, then push again",
                amount(format!(
                    "{} and {} free, {shown} and {} of gas needed",
                    tokens(wallet_atto, "ANT"),
                    tokens(wallet_gas_wei, "ETH"),
                    tokens(gas, "ETH")
                ))
            ),
        );
    }
    // No budget limit (the operator's own account): the wallet pays, within
    // the upload limits.
    if remaining_atto >= NO_BUDGET_LIMIT / 2 {
        return answer(
            true,
            format!(
                "paid from the archiver's wallet for {owner}{}",
                amount(format!("this push estimated at {shown}"))
            ),
        );
    }
    // The figure left is after this push's estimate (writes still in flight
    // are counted at their estimates too): it can go up once a write settles
    // below its estimate, so it says "about".
    if remaining_atto >= need {
        return answer(
            true,
            format!(
                "paid from {owner}'s sponsored budget{}",
                amount(format!(
                    "this push estimated at {shown}; about {} left after it, settled once it is archived",
                    tokens(remaining_atto.saturating_sub(need), "ANT")
                ))
            ),
        );
    }
    // Short only because pushes still being archived hold their estimates:
    // that clears by itself within a minute or so.
    if held_atto > 0 && remaining_atto.saturating_add(held_atto) >= need {
        return Decision {
            held_only: true,
            ..answer(
                false,
                if show_amounts {
                    format!(
                        "{owner}'s sponsored archiving budget is held by pushes still being archived ({} reserved until they settle, {} free, {shown} needed): try again in a minute",
                        tokens(held_atto, "ANT"),
                        tokens(remaining_atto, "ANT")
                    )
                } else {
                    format!(
                        "{owner}'s sponsored archiving budget is held by pushes still being archived: try again in a minute"
                    )
                },
            )
        };
    }
    answer(
        false,
        if show_amounts {
            format!(
                "{owner}'s sponsored archiving budget has {} left, not enough for {shown}: ask an admin to raise it",
                tokens(remaining_atto, "ANT")
            )
        } else {
            format!(
                "{owner}'s sponsored archiving budget cannot cover this push: ask an admin to raise {owner}'s budget"
            )
        },
    )
}

/// Whether an archive whose head lists segments of `sizes` can take one more
/// segment: under the manifest limit, or able to compact (two adjacent
/// segments fit one `cap`). `Some(reason)` when it cannot.
#[must_use]
pub fn archive_full(sizes: &[u64], max_segments: usize, cap: u64) -> Option<String> {
    if sizes.len() < max_segments {
        return None;
    }
    let compactable = sizes
        .windows(2)
        .any(|w| w.iter().copied().fold(0u64, u64::saturating_add) <= cap);
    (!compactable).then(|| {
        format!(
            "it lists {} segments (the limit) and no two adjacent ones fit one segment",
            sizes.len()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const SMALL: PushNeeds = PushNeeds {
        new_bytes: MIB,
        max_object: MIB,
        max_commit: MIB,
        objects: 3,
        refs_after: 1,
        refs_before: 0,
        ref_updates: 1,
        commits: 1,
        boundary: 1,
        new_ref_bytes: 0,
        tags: 0,
        // The commit stands on its archived parent (the boundary).
        parents: 1,
        walk_bytes: 0,
    };
    const NONE: Work = Work {
        compactions: 0,
        checkpoint_bytes: 0,
        interim_versions: 0,
        segment_cap: 64 * MIB,
        mirror_room: None,
        history_room: None,
        manifest_room: None,
        record_bytes: 0,
    };
    const RICH: u128 = u128::MAX;
    const CHUNK: u128 = 15_625_000_000_000_000;
    const POINTER: u128 = 11_718_750_000_000_000;

    fn rich() -> Means {
        Means {
            remaining_atto: RICH,
            held_atto: 0,
            wallet_atto: RICH,
            wallet_gas_wei: RICH,
        }
    }

    /// The devnet's prices as measured (2026-11-18): a 2 MB segment and a
    /// 4.6 KB manifest both cost 0.046875 ANT (3 chunks), a Pointer 0.01171875.
    fn devnet() -> Observed {
        let row = |what: &str, bytes: u64, storage_atto: u128| PaymentRow {
            at: 0,
            login: "alice".to_string(),
            archive_id: String::new(),
            version: None,
            what: what.to_string(),
            bytes,
            storage_atto,
            gas_wei: 0,
            paid_by: PaidBy::Sponsor,
            wallet: None,
            status: "done".to_string(),
            measured: true,
        };
        Observed::default()
            .with(&row("segment", 2_099_889, 3 * CHUNK))
            .with(&row("manifest", 4_627, 3 * CHUNK))
            .with(&row("pointer", 0, POINTER))
    }

    #[test]
    fn the_estimate_counts_chunks_at_the_observed_prices() {
        let o = devnet();
        assert_eq!(o.chunk_atto, CHUNK);
        // A small push: 3 chunks and a datamap for its segment, the same for
        // its manifest, and a Pointer (the devnet's chunk price is learned
        // from 3 chunks, so this is above what it costs).
        assert_eq!(estimate(SMALL, NONE, o), 8 * CHUNK + POINTER);
        // A ref-only push: a manifest and a Pointer.
        let refs_only = PushNeeds {
            new_bytes: 0,
            objects: 0,
            ..SMALL
        };
        assert_eq!(estimate(refs_only, NONE, o), 4 * CHUNK + POINTER);
        // 40 MiB: its pack bound is just over 10 chunks of 4,190,208 bytes.
        let big = PushNeeds {
            new_bytes: 40 * MIB,
            ..SMALL
        };
        assert!(pack_bound(big) > 40 * MIB);
        assert_eq!(estimate(big, NONE, o), (12 + 4) * CHUNK + POINTER);
        // A checkpoint of 20 MiB of history and two interim versions: their
        // segments (4 more chunks each), manifests and Pointers, and the
        // checkpoint's version.
        let work = Work {
            compactions: 1,
            checkpoint_bytes: 20 * MIB,
            interim_versions: 2,
            ..NONE
        };
        let want = (4 + 2 * 4 + 7 + 4 * 4) * CHUNK + 4 * POINTER;
        assert_eq!(estimate(SMALL, work, o), want);
        assert_eq!(chunks(1), 3);
        assert_eq!(chunks(CHUNK_BYTES * 5 + 1), 6);
    }

    #[test]
    fn a_sealed_record_per_version_is_reserved() {
        let o = devnet();
        let big = record_bytes(256, MAX_ARTIFACTS);
        let sealed = Work {
            record_bytes: big,
            ..NONE
        };
        assert_eq!(
            estimate(SMALL, sealed, o) - estimate(SMALL, NONE, o),
            u128::from(chunks_paid(big)) * o.chunk_atto
        );
        // The estimate follows what the record will list.
        assert!(record_bytes(256, MAX_ARTIFACTS) > record_bytes(1, 0));
        assert_eq!(
            record_bytes(1, MAX_ARTIFACTS + 5),
            record_bytes(1, MAX_ARTIFACTS)
        );
        assert!(gas_needed(sealed, o) > gas_needed(NONE, o) || o.gas_write_wei == 0);
    }

    #[test]
    fn a_push_over_the_upload_limits_is_refused_with_where_to_raise_them() {
        let limits = PushLimits {
            max_atto: 2 * UNIT,
            max_gas_wei: UNIT / 1000,
        };
        let page = "http://127.0.0.1:3380/#/account";
        assert_eq!(
            over_push_limits("alice", 2 * UNIT, UNIT / 1000, limits, true, page),
            None,
            "at the limits"
        );
        let tokens_over =
            over_push_limits("alice", 3 * UNIT, 0, limits, true, page).unwrap_or_default();
        assert!(tokens_over.contains("3 ANT in tokens"), "{tokens_over}");
        assert!(
            tokens_over.contains("upload limit of 2 ANT per push"),
            "{tokens_over}"
        );
        assert!(tokens_over.contains(page), "{tokens_over}");
        let gas_over =
            over_push_limits("alice", UNIT, UNIT / 100, limits, true, page).unwrap_or_default();
        assert!(gas_over.contains("0.01 ETH in gas"), "{gas_over}");
        assert!(gas_over.contains("0.001 ETH per push"), "{gas_over}");
        // A collaborator learns what to do, not the owner's figures; an
        // organization (which never signs in) keeps the default limits.
        let other = over_push_limits("alice", 3 * UNIT, 0, limits, false, page).unwrap_or_default();
        assert!(other.contains("for alice's repositories"), "{other}");
        assert!(other.contains("push in smaller parts"), "{other}");
        assert!(
            other.contains("if alice is a person rather than an organization"),
            "{other}"
        );
        assert!(!other.contains("2 ANT"), "{other}");
        // The defaults let an ordinary push through.
        assert_eq!(
            over_push_limits(
                "alice",
                UNIT,
                UNIT / 10_000,
                PushLimits::default(),
                true,
                ""
            ),
            None
        );
    }

    #[test]
    fn the_gas_estimate_is_unknown_before_any_gas_was_seen() {
        assert_eq!(gas_estimate(NONE, Observed::default()), 0);
        let seen = Observed {
            gas_write_wei: 1000,
            ..Observed::default()
        };
        assert_eq!(
            gas_estimate(NONE, seen),
            4000,
            "a segment, a manifest, a Pointer and an approval"
        );
        assert_eq!(
            gas_needed(NONE, seen),
            MIN_GAS_WEI,
            "what admission requires is at least the minimum"
        );
    }

    #[test]
    fn an_account_with_no_budget_limit_is_paid_by_the_wallet() {
        let o = Observed::default();
        let means = Means {
            remaining_atto: NO_BUDGET_LIMIT,
            held_atto: 0,
            wallet_atto: RICH,
            wallet_gas_wei: RICH,
        };
        let d = decide("forge-admin", SMALL, None, means, o, NONE, true);
        assert!(d.ok, "{}", d.reason);
        assert!(
            d.reason.starts_with(
                "paid from the archiver's wallet for forge-admin (this push estimated at"
            ),
            "{}",
            d.reason
        );
        assert!(!d.reason.contains("left after it"), "{}", d.reason);
    }

    #[test]
    fn before_any_price_is_observed_the_bootstrap_prices_apply() {
        let unknown = Observed::default();
        assert!(!unknown.known());
        let e = estimate(SMALL, NONE, unknown);
        assert_eq!(e, 8 * BOOTSTRAP.chunk_atto + BOOTSTRAP.pointer_atto);
        assert!(
            e > estimate(SMALL, NONE, devnet()),
            "above the devnet's prices"
        );
        let s = |remaining_atto| Means {
            remaining_atto,
            held_atto: 0,
            wallet_atto: RICH,
            wallet_gas_wei: RICH,
        };
        assert!(decide("alice", SMALL, None, s(e), unknown, NONE, true).ok);
        let short = decide("alice", SMALL, None, s(e - 1), unknown, NONE, true);
        assert!(!short.ok, "one atto left is no longer enough");
        assert_eq!(short.need_atto, e);
    }

    #[test]
    fn splits_are_bounded_from_the_pack() {
        let cap = 64 * MIB;
        assert_eq!(interim_bound(cap, cap), 0);
        assert_eq!(interim_bound(cap + 1, cap), 3);
        // Three commits of 40 MiB: no two fit one segment, so three parts;
        // the bound allows five (and one more where the tags begin).
        assert!(interim_bound(120 * MIB, cap) + 1 >= 3);
        assert_eq!(interim_bound(120 * MIB, cap), 4);
        assert_eq!(interim_bound(1, 0), 0);
        // History capacity: 127 caps (256 segments, two adjacent ones always
        // fit one below it).
        assert_eq!(history_capacity(cap), 127 * cap);
    }

    #[test]
    fn sponsored_pushes_need_the_budget_and_the_wallets_tokens_and_gas() {
        let o = devnet();
        let need = estimate(SMALL, NONE, o);
        let gas = gas_needed(NONE, o);
        let s = |remaining_atto, wallet_atto, wallet_gas_wei| Means {
            remaining_atto,
            held_atto: 0,
            wallet_atto,
            wallet_gas_wei,
        };
        let ok = decide("alice", SMALL, None, s(need, RICH, RICH), o, NONE, true);
        assert!(ok.ok, "{}", ok.reason);
        assert_eq!((ok.need_atto, ok.need_gas_wei), (need, gas));
        let no = decide("alice", SMALL, None, s(need - 1, RICH, RICH), o, NONE, true);
        assert!(!no.ok);
        assert!(
            no.reason.contains("ask an admin to raise it"),
            "{}",
            no.reason
        );
        let dry = decide("alice", SMALL, None, s(RICH, need - 1, RICH), o, NONE, true);
        assert!(!dry.ok, "the forge's wallet cannot pay");
        assert!(
            dry.reason.contains("the forge's wallet cannot pay")
                && dry.reason.contains("its operator must fund it"),
            "{}",
            dry.reason
        );
        let no_gas = decide("alice", SMALL, None, s(RICH, RICH, gas - 1), o, NONE, true);
        assert!(!no_gas.ok, "nor without gas");
    }

    #[test]
    fn the_archivers_wallet_needs_tokens_and_enough_gas() {
        let o = devnet();
        let need = estimate(SMALL, NONE, o);
        let with = |wallet_atto, wallet_gas_wei| {
            decide(
                "bob",
                SMALL,
                None,
                Means {
                    remaining_atto: RICH,
                    held_atto: 0,
                    wallet_atto,
                    wallet_gas_wei,
                },
                o,
                NONE,
                true,
            )
        };
        assert!(with(need, MIN_GAS_WEI).ok);
        assert!(!with(need, MIN_GAS_WEI - 1).ok, "not enough gas");
        assert!(!with(need, 1).ok, "one wei of gas cannot pay");
        assert!(!with(need - 1, UNIT).ok, "not enough tokens");
        let big_gas = Observed {
            gas_write_wei: UNIT,
            ..o
        };
        // A segment, a manifest and a Pointer update, and one approval.
        assert_eq!(gas_needed(NONE, big_gas), 4 * UNIT);
    }

    #[test]
    fn manifest_growth_counts_a_prerequisite_per_parent_link() {
        // Three merges of the same 1,400 archived parents, archived in three
        // parts: each part lists all 1,400 as prerequisites.
        let merges = PushNeeds {
            commits: 3,
            parents: 3 * 1400,
            boundary: 1400,
            ref_updates: 1,
            ..SMALL
        };
        let listed = 3 * 1400 * MANIFEST_OID_BYTES;
        assert!(manifest_growth(merges, NONE) >= listed);
        let once = PushNeeds {
            parents: 1400,
            ..merges
        };
        assert!(manifest_growth(merges, NONE) > manifest_growth(once, NONE));
    }

    #[test]
    fn split_work_counts_header_lines() {
        // A pack bound just under the cap, from a merge of 2,000 archived
        // parents: its header lines (about 256 KB) take the segments over it,
        // so one more part is planned (and paid for).
        let cap = 64 * MIB;
        let merge = PushNeeds {
            new_bytes: cap - 200 * 1024,
            objects: 3,
            commits: 1,
            parents: 2000,
            ref_updates: 1,
            ..SMALL
        };
        assert!(pack_bound(merge) < cap, "the pack alone fits");
        assert!(
            archive_bound(merge) > cap,
            "with its header lines it does not"
        );
        assert_eq!(
            archive_bound(merge) - pack_bound(merge),
            (1 + 2000 + 1) * HEADER_LINE_BYTES
        );
        assert!(interim_bound(archive_bound(merge), cap) > interim_bound(pack_bound(merge), cap));
    }

    #[test]
    fn limits_and_full_archives_are_refused_whatever_the_means() {
        let at = |n: PushNeeds, w: Work| decide("alice", n, None, rich(), devnet(), w, true);
        let over = |n: PushNeeds| !at(n, NONE).ok;
        assert!(over(PushNeeds {
            max_object: MAX_OBJECT_BYTES + 1,
            ..SMALL
        }));
        assert!(!over(PushNeeds {
            max_object: MAX_OBJECT_BYTES,
            ..SMALL
        }));
        assert!(over(PushNeeds {
            objects: MAX_PUSH_OBJECTS + 1,
            ..SMALL
        }));
        assert!(over(PushNeeds {
            refs_after: MAX_REFS + 1,
            ..SMALL
        }));
        assert!(!over(PushNeeds {
            refs_after: MAX_REFS,
            ..SMALL
        }));
        // One commit must fit one segment (with room for the bundle's overhead).
        let cap = NONE.segment_cap;
        assert!(!over(PushNeeds {
            max_commit: cap - SEGMENT_OVERHEAD_BYTES,
            ..SMALL
        }));
        let one = at(
            PushNeeds {
                max_commit: cap - SEGMENT_OVERHEAD_BYTES + 1,
                ..SMALL
            },
            NONE,
        );
        assert!(!one.ok);
        assert!(one.reason.contains("per commit"), "{}", one.reason);
        // The mirror must have room for the push's pack bound.
        let room = |r| Work {
            mirror_room: Some(r),
            ..NONE
        };
        assert!(at(SMALL, room(pack_bound(SMALL))).ok);
        let tight = at(SMALL, room(pack_bound(SMALL) - 1));
        assert!(!tight.ok);
        assert!(tight.reason.contains("room for"), "{}", tight.reason);
        let full = archive_full(&[40, 40, 40], 3, 64);
        assert!(full.is_some());
        assert!(!decide("alice", SMALL, full, rich(), devnet(), NONE, true).ok);
        assert_eq!(archive_full(&[40, 20, 40], 3, 64), None, "two adjacent fit");
        assert_eq!(archive_full(&[40, 40], 3, 64), None, "under the limit");
    }

    #[test]
    fn each_unknown_price_is_bootstrapped_alone() {
        let chunk_only = Observed {
            chunk_atto: CHUNK,
            pointer_atto: 0,
            gas_write_wei: 0,
        };
        let o = chunk_only.or_bootstrap();
        assert_eq!(o.chunk_atto, CHUNK, "the observed chunk price");
        assert_eq!(o.pointer_atto, BOOTSTRAP.pointer_atto, "not one atto");
        assert_eq!(
            estimate(SMALL, NONE, chunk_only),
            8 * CHUNK + BOOTSTRAP.pointer_atto
        );
    }

    #[test]
    fn the_archive_and_its_manifest_must_have_room() {
        let at = |w: Work| decide("alice", SMALL, None, rich(), devnet(), w, true);
        let history = |r| Work {
            history_room: Some(r),
            ..NONE
        };
        assert!(at(history(pack_bound(SMALL))).ok);
        let full = at(history(pack_bound(SMALL) - 1));
        assert!(!full.ok);
        assert!(full.reason.contains("full"), "{}", full.reason);
        let growth = manifest_growth(SMALL, NONE);
        // A segment, its pieces, two tips and a prerequisite, a tip for its
        // one commit and a prerequisite for its one parent link (any split
        // part's heads and prerequisites), no new ref.
        assert_eq!(
            growth,
            MANIFEST_SEGMENT_BYTES
                + (pack_bound(SMALL).div_ceil(MANIFEST_PIECE_SIZE) + 1) * MANIFEST_PIECE_BYTES
                + 5 * MANIFEST_OID_BYTES
        );
        let manifest = |r| Work {
            manifest_room: Some(r),
            ..NONE
        };
        assert!(at(manifest(growth)).ok);
        let no_room = at(manifest(growth - 1));
        assert!(!no_room.ok);
        assert!(no_room.reason.contains("manifest"), "{}", no_room.reason);
        // Many branches updated at once grow it more, and new refs by the
        // bytes the forge measured for them (escaping included).
        let wide = PushNeeds {
            ref_updates: 1000,
            new_ref_bytes: 1000 * 546,
            ..SMALL
        };
        assert!(manifest_growth(wide, NONE) > 1000 * (2 * MANIFEST_OID_BYTES + 546));
    }

    #[test]
    fn collaborators_learn_why_but_not_the_owners_figures() {
        let o = devnet();
        let need = estimate(SMALL, NONE, o);
        let s = |remaining_atto| Means {
            remaining_atto,
            held_atto: 0,
            wallet_atto: RICH,
            wallet_gas_wei: RICH,
        };
        let owner = decide("alice", SMALL, None, s(need - 1), o, NONE, true);
        assert!(owner.reason.contains("ANT left"), "{}", owner.reason);
        let other = decide("alice", SMALL, None, s(need - 1), o, NONE, false);
        assert!(!other.ok);
        assert!(
            !other.reason.contains("ANT"),
            "no amounts: {}",
            other.reason
        );
        assert!(other.reason.contains("budget"), "{}", other.reason);
        // The owner may be an organization (nobody signs in as one): the
        // remedy is the admin's.
        assert!(
            other
                .reason
                .contains("ask an admin to raise alice's budget"),
            "{}",
            other.reason
        );
        // The owner's own push: the estimate, and what is left after it.
        let mine = decide("alice", SMALL, None, s(need * 3), o, NONE, true);
        assert!(mine.ok);
        assert!(
            mine.reason.contains(&format!(
                "this push estimated at {}; about {} left after it",
                tokens(need, "ANT"),
                tokens(need * 2, "ANT")
            )),
            "{}",
            mine.reason
        );
        // Short only because other pushes still hold their estimates: said
        // so, with "try again", not as a spent budget.
        let held = |remaining_atto, held_atto| Means {
            remaining_atto,
            held_atto,
            wallet_atto: RICH,
            wallet_gas_wei: RICH,
        };
        let busy = decide("alice", SMALL, None, held(0, need * 5), o, NONE, true);
        assert!(!busy.ok && busy.held_only);
        assert!(
            busy.reason.contains("held by pushes still being archived")
                && busy.reason.contains("try again in a minute")
                && !busy.reason.contains("0 ANT left"),
            "{}",
            busy.reason
        );
        let busy_other = decide("alice", SMALL, None, held(0, need * 5), o, NONE, false);
        assert!(!busy_other.reason.contains("ANT"), "{}", busy_other.reason);
        let spent = decide("alice", SMALL, None, held(0, need - 1), o, NONE, true);
        assert!(!spent.held_only);
        assert!(
            spent.reason.contains("left, not enough"),
            "{}",
            spent.reason
        );
        let accepted = decide("alice", SMALL, None, s(RICH), o, NONE, false);
        assert!(accepted.ok);
        assert!(!accepted.reason.contains("ANT"), "{}", accepted.reason);
        let dry = Means {
            remaining_atto: RICH,
            held_atto: 0,
            wallet_atto: 0,
            wallet_gas_wei: 0,
        };
        assert!(!decide("alice", SMALL, None, dry, o, NONE, false)
            .reason
            .contains("ETH"));
    }

    #[test]
    fn chunks_follow_self_encryption_and_count_the_datamap() {
        // 12 MiB less 6 KiB is just over three 4,190,208-byte chunks.
        let b = 12 * 1024 * 1024 - 6 * 1024;
        assert_eq!(chunks(b), 4);
        assert_eq!(chunks_paid(b), 5, "and the public datamap");
        assert_eq!(chunks_paid(1), 4, "three chunks and the datamap");
        // Compactions crossing the target are each a version and a rewrite.
        let w = Work {
            compactions: 2,
            checkpoint_bytes: 8 * MIB,
            ..NONE
        };
        let o = devnet();
        assert_eq!(
            estimate(SMALL, w, o) - estimate(SMALL, NONE, o),
            2 * (u128::from(chunks_paid(8 * MIB) + chunks_paid(MANIFEST_OVERHEAD_BYTES))
                * o.chunk_atto
                + o.pointer_atto)
        );
    }

    #[test]
    fn amounts_read_like_tokens() {
        assert_eq!(tokens(0, "ANT"), "0 ANT");
        assert_eq!(tokens(UNIT, "ANT"), "1 ANT");
        assert_eq!(tokens(UNIT / 2 + UNIT * 3, "ANT"), "3.5 ANT");
        assert_eq!(tokens(1_234_000_000_000_000, "ANT"), "0.001234 ANT");
        assert_eq!(tokens(5, "ANT"), "0.000000… ANT");
    }
}
