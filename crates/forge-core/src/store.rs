//! The immutable-store seam. The only production implementation is the
//! local-devnet Autonomi store (`forge-autonomi`); fakes exist for unit tests only.
//!
//! Writes cost money on Autonomi. A store pays with one wallet, the
//! operator's own: the `*_paid` writes report what that wallet paid for each
//! write. Fakes keep the defaults: free writes, no wallet.

use std::future::Future;

use crate::digest::Digest;
use crate::private::SealedBlob;

/// Store failures, classified so the archiver can retry or fail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// Network unreachable / timed out (retryable).
    #[error("store unavailable: {0}")]
    Unavailable(String),
    /// Address not found.
    #[error("not found: {0}")]
    NotFound(String),
    /// Returned bytes failed a check.
    #[error("integrity: {0}")]
    Integrity(String),
    /// Refused by policy (e.g. private plaintext).
    #[error("refused: {0}")]
    Refused(String),
    /// Withdrawn by its caller just before it began: nothing was sent or
    /// paid (see [`ImmutableStore::put_public_paid_if`]).
    #[error("withdrawn: {0}")]
    Withdrawn(String),
}

/// What one write cost its wallet: the payment token (atto, storage) and the
/// gas (wei) spent, measured as balance differences around the write while
/// the wallet served that write alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Paid {
    /// Payment tokens spent on storage (atto; 10^18 atto = 1 token).
    pub storage_atto: u128,
    /// Gas spent on the payment transactions (wei).
    pub gas_wei: u128,
    /// The balances could not be read after the write: its cost is unknown
    /// (the amounts above are then 0, not a measurement).
    pub unmeasured: bool,
}

/// A paid write that failed, with what its wallet paid anyway (chunks paid
/// for before a later chunk, the datamap or the Pointer failed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaidError {
    /// Why the write failed.
    pub error: StoreError,
    /// What the wallet paid for it nonetheless.
    pub paid: Paid,
}

impl From<StoreError> for PaidError {
    fn from(error: StoreError) -> Self {
        Self {
            error,
            paid: Paid::default(),
        }
    }
}

/// A wallet's balances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Balances {
    /// Payment tokens (atto).
    pub tokens_atto: u128,
    /// Gas (wei).
    pub gas_wei: u128,
}

/// Immutable content plus the one mutable recovery Pointer.
pub trait ImmutableStore: Send + Sync {
    /// Store public bytes; returns the public datamap address.
    fn put_public(&self, bytes: Vec<u8>)
        -> impl Future<Output = Result<Digest, StoreError>> + Send;
    /// Fetch public bytes by datamap address.
    fn get_public(
        &self,
        address: Digest,
    ) -> impl Future<Output = Result<Vec<u8>, StoreError>> + Send;
    /// Store a sealed private blob; returns the private datamap bytes. The
    /// [`SealedBlob`] type guarantees authenticated encryption happened first.
    fn put_private(
        &self,
        sealed: SealedBlob,
    ) -> impl Future<Output = Result<Vec<u8>, StoreError>> + Send;
    /// Fetch a private blob by its datamap bytes.
    fn get_private(
        &self,
        datamap: Vec<u8>,
    ) -> impl Future<Output = Result<Vec<u8>, StoreError>> + Send;
    /// Point the Pointer owned by `owner_seed` at `target`; returns the Pointer address.
    fn pointer_publish(
        &self,
        owner_seed: [u8; 32],
        target: Digest,
    ) -> impl Future<Output = Result<Digest, StoreError>> + Send;
    /// Drop any in-memory cache of fetched content, so the next reads go to the
    /// network (used when local caches are evicted; default: nothing to drop).
    fn evict_memory(&self) {}
    /// Current Pointer target, if the Pointer exists.
    fn pointer_get(
        &self,
        pointer: Digest,
    ) -> impl Future<Output = Result<Option<Digest>, StoreError>> + Send;

    /// [`ImmutableStore::put_public`], reporting what it paid (also when it fails).
    fn put_public_paid(
        &self,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<(Digest, Paid), PaidError>> + Send {
        async move { Ok((self.put_public(bytes).await?, Paid::default())) }
    }

    /// [`Self::put_public_paid`], if `ready` still says so once everything
    /// before the write is done (the wallet's own waits included): its
    /// answer is the last thing before the write begins. An error from
    /// `ready` is returned as is ([`StoreError::Withdrawn`]: the caller
    /// withdrew it), with nothing sent or paid.
    fn put_public_paid_if<R>(
        &self,
        bytes: Vec<u8>,
        ready: R,
    ) -> impl Future<Output = Result<(Digest, Paid), PaidError>> + Send
    where
        R: Future<Output = Result<(), StoreError>> + Send,
    {
        async move {
            ready.await.map_err(|error| PaidError {
                error,
                paid: Paid::default(),
            })?;
            self.put_public_paid(bytes).await
        }
    }

    /// [`ImmutableStore::put_private`], reporting what it paid (also when it fails).
    fn put_private_paid(
        &self,
        sealed: SealedBlob,
    ) -> impl Future<Output = Result<(Vec<u8>, Paid), PaidError>> + Send {
        async move { Ok((self.put_private(sealed).await?, Paid::default())) }
    }

    /// [`ImmutableStore::pointer_publish`], reporting what it paid (also when it fails).
    fn pointer_publish_paid(
        &self,
        owner_seed: [u8; 32],
        target: Digest,
    ) -> impl Future<Output = Result<(Digest, Paid), PaidError>> + Send {
        async move {
            Ok((
                self.pointer_publish(owner_seed, target).await?,
                Paid::default(),
            ))
        }
    }

    /// The address of the Pointer `owner_seed` owns, derived without the
    /// network (`None`: this store cannot derive it).
    fn pointer_address(&self, owner_seed: [u8; 32]) -> Option<Digest> {
        let _ = owner_seed;
        None
    }

    /// The address of the wallet this store pays with (`None`: no wallet).
    fn payer_address(&self) -> Option<String> {
        None
    }

    /// The paying wallet's balances.
    fn balances(&self) -> impl Future<Output = Result<Balances, StoreError>> + Send {
        async { Err(StoreError::Refused("this store has no wallet".to_string())) }
    }

    /// Why spending is halted (a payment that did not finish cleanly), read
    /// locally with no network call: `None` when it is not. Default: `None`.
    fn spending_halt(&self) -> Option<String> {
        None
    }

    /// Whether a paid write of this store is under way now (until it is
    /// recorded, its balances read as nothing to spend), read locally with
    /// no network call. Default: `false`.
    fn payment_under_way(&self) -> bool {
        false
    }

    /// Why this store pays nothing now, if it guards its spending and says
    /// so (a halt, a floor or a ceiling reached). Default: `None`.
    fn spend_refusal(&self) -> impl Future<Output = Option<String>> + Send {
        async { None }
    }

    /// The caller has durably recorded what the paid writes since the last
    /// call produced: a store that guards its spending may forget them now
    /// (a crash before this call means they may be paid again on retry).
    /// Default: nothing to do.
    fn payments_recorded(&self) {}

    /// The caller could not record what paid writes produced (`why`): a store
    /// that guards its spending stops paying, since a retry would pay again.
    /// Default: nothing to do.
    fn payments_unrecorded(&self, why: &str) {
        let _ = why;
    }
}
