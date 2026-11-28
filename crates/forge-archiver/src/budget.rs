//! Enforced in-process byte budget shared by uploads, downloads and decryption.

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Default archiver-wide budget.
pub const DEFAULT_BUDGET_BYTES: u64 = 768 * 1024 * 1024;

/// A shared budget, counted in KiB permits.
#[derive(Clone, Debug)]
pub struct ByteBudget {
    sem: Arc<Semaphore>,
    total_kib: u32,
}

/// A held reservation; dropping it returns the bytes to the budget.
#[derive(Debug)]
pub struct Reservation {
    _permit: OwnedSemaphorePermit,
}

/// Budget failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BudgetError {
    /// The request can never fit.
    #[error("request of {0} bytes exceeds the whole budget")]
    TooLarge(u64),
    /// The budget was closed.
    #[error("budget closed")]
    Closed,
}

fn kib(bytes: u64) -> u64 {
    bytes.div_ceil(1024).max(1)
}

impl ByteBudget {
    /// Budget of `bytes`.
    #[must_use]
    pub fn new(bytes: u64) -> Self {
        let total_kib = u32::try_from(kib(bytes)).unwrap_or(u32::MAX);
        Self {
            sem: Arc::new(Semaphore::new(total_kib as usize)),
            total_kib,
        }
    }

    /// Total budget in bytes.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        u64::from(self.total_kib) * 1024
    }

    /// Wait until `bytes` fit, then hold them.
    ///
    /// # Errors
    /// [`BudgetError::TooLarge`] if `bytes` exceeds the whole budget.
    pub async fn reserve(&self, bytes: u64) -> Result<Reservation, BudgetError> {
        let need = kib(bytes);
        if need > u64::from(self.total_kib) {
            return Err(BudgetError::TooLarge(bytes));
        }
        let need = u32::try_from(need).map_err(|_| BudgetError::TooLarge(bytes))?;
        let permit = Arc::clone(&self.sem)
            .acquire_many_owned(need)
            .await
            .map_err(|_| BudgetError::Closed)?;
        Ok(Reservation { _permit: permit })
    }
}
