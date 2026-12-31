use std::{
    fmt,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

/// Stable failures returned by the shared image allocation counter.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("resource limit exceeded for {resource}: required {required}, limit {limit}")]
    ResourceLimit {
        resource: &'static str,
        required: u64,
        limit: u64,
    },
    #[error("invalid edit command: {0}")]
    InvalidCommand(&'static str),
}

/// Conservative allocation granularity for protected anonymous pixel maps.
///
/// Linux base-page configurations in the supported architecture set are at
/// most 64 KiB. Rounding the mapping request and its budget charge to the same
/// boundary prevents many tiny images from hiding page-rounding cost outside
/// the shared image-memory limit.
pub const PROTECTED_MAPPING_GRANULARITY_BYTES: u64 = 64 * 1024;

/// Rounds an initialized pixel payload to the protected mapping charge.
#[must_use]
pub const fn protected_mapping_allocation_bytes(payload_bytes: u64) -> Option<u64> {
    if payload_bytes == 0 {
        return Some(0);
    }
    match payload_bytes.checked_add(PROTECTED_MAPPING_GRANULARITY_BYTES - 1) {
        Some(adjusted) => Some(
            (adjusted / PROTECTED_MAPPING_GRANULARITY_BYTES) * PROTECTED_MAPPING_GRANULARITY_BYTES,
        ),
        None => None,
    }
}

/// Process-wide checked accounting for resident image and encoded-image payloads.
///
/// The counter deliberately measures retained payload capacity rather than RSS:
/// allocator bookkeeping, protocol objects, and non-image application state are
/// outside its scope. Cloning a reservation keeps one charge alive without
/// charging the same shared allocation twice.
#[derive(Clone)]
pub struct ImageMemoryBudget {
    inner: Arc<BudgetInner>,
}

struct BudgetInner {
    limit: AtomicU64,
    in_use: AtomicU64,
    high_water: AtomicU64,
    mutation: Mutex<()>,
}

impl fmt::Debug for ImageMemoryBudget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImageMemoryBudget")
            .field("limit", &self.limit())
            .field("in_use", &self.in_use())
            .field("high_water", &self.high_water())
            .finish()
    }
}

impl ImageMemoryBudget {
    #[must_use]
    pub fn new(limit: u64) -> Self {
        Self {
            inner: Arc::new(BudgetInner {
                limit: AtomicU64::new(limit),
                in_use: AtomicU64::new(0),
                high_water: AtomicU64::new(0),
                mutation: Mutex::new(()),
            }),
        }
    }

    #[must_use]
    pub fn limit(&self) -> u64 {
        self.inner.limit.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn in_use(&self) -> u64 {
        self.inner.in_use.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn available(&self) -> u64 {
        self.limit().saturating_sub(self.in_use())
    }

    #[must_use]
    pub fn high_water(&self) -> u64 {
        self.inner.high_water.load(Ordering::Acquire)
    }

    /// Returns whether `reservation` charges this exact shared counter.
    #[must_use]
    pub fn owns(&self, reservation: &ImageMemoryReservation) -> bool {
        Arc::ptr_eq(&self.inner, &reservation.inner.budget)
    }

    /// Atomically applies a reloaded limit without invalidating live leases.
    ///
    /// A lower limit is rejected when currently retained payloads already
    /// exceed it, leaving the previous limit unchanged.
    pub fn try_set_limit(&self, limit: u64) -> Result<(), MemoryError> {
        let _guard = lock_mutation(&self.inner);
        let in_use = self.inner.in_use.load(Ordering::Acquire);
        if in_use > limit {
            return Err(MemoryError::ResourceLimit {
                resource: "image_memory_bytes",
                required: in_use,
                limit,
            });
        }
        self.inner.limit.store(limit, Ordering::Release);
        Ok(())
    }

    /// Atomically reserves `bytes` until the returned lease and all its clones drop.
    pub fn try_reserve(&self, bytes: u64) -> Result<ImageMemoryReservation, MemoryError> {
        self.reserve_raw(bytes)?;
        Ok(ImageMemoryReservation {
            inner: Arc::new(ReservationInner {
                budget: Arc::clone(&self.inner),
                bytes: AtomicU64::new(bytes),
            }),
        })
    }

    fn reserve_raw(&self, bytes: u64) -> Result<(), MemoryError> {
        let _guard = lock_mutation(&self.inner);
        let current = self.inner.in_use.load(Ordering::Acquire);
        let limit = self.inner.limit.load(Ordering::Acquire);
        let required = current
            .checked_add(bytes)
            .ok_or(MemoryError::ResourceLimit {
                resource: "image_memory_bytes",
                required: u64::MAX,
                limit,
            })?;
        if required > limit {
            return Err(MemoryError::ResourceLimit {
                resource: "image_memory_bytes",
                required,
                limit,
            });
        }
        self.inner.in_use.store(required, Ordering::Release);
        self.inner.high_water.fetch_max(required, Ordering::AcqRel);
        Ok(())
    }

    fn release_raw(&self, bytes: u64) {
        let _guard = lock_mutation(&self.inner);
        let current = self.inner.in_use.load(Ordering::Acquire);
        self.inner
            .in_use
            .store(current.saturating_sub(bytes), Ordering::Release);
    }
}

/// Cloneable lease for one uniquely allocated image payload or checked peak.
///
/// Clones represent shared owners of the same allocation and therefore retain
/// one charge. Callers allocating another buffer must acquire another lease.
pub struct ImageMemoryReservation {
    inner: Arc<ReservationInner>,
}

struct ReservationInner {
    budget: Arc<BudgetInner>,
    bytes: AtomicU64,
}

impl fmt::Debug for ImageMemoryReservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImageMemoryReservation")
            .field("bytes", &self.bytes())
            .finish_non_exhaustive()
    }
}

impl Clone for ImageMemoryReservation {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl ImageMemoryReservation {
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.inner.bytes.load(Ordering::Acquire)
    }

    /// Changes the charge while preserving this reservation's shared identity.
    ///
    /// Growing is checked atomically before the charge changes. Shrinking
    /// releases capacity immediately for other subsystems.
    pub fn try_resize(&mut self, bytes: u64) -> Result<(), MemoryError> {
        if Arc::strong_count(&self.inner) != 1 {
            return Err(MemoryError::InvalidCommand(
                "cannot resize a shared image-memory reservation",
            ));
        }
        let current = self.bytes();
        match bytes.cmp(&current) {
            std::cmp::Ordering::Greater => {
                let delta = bytes - current;
                ImageMemoryBudget {
                    inner: Arc::clone(&self.inner.budget),
                }
                .reserve_raw(delta)?;
                self.inner.bytes.fetch_add(delta, Ordering::AcqRel);
            }
            std::cmp::Ordering::Less => {
                let delta = current - bytes;
                self.inner.bytes.fetch_sub(delta, Ordering::AcqRel);
                ImageMemoryBudget {
                    inner: Arc::clone(&self.inner.budget),
                }
                .release_raw(delta);
            }
            std::cmp::Ordering::Equal => {}
        }
        Ok(())
    }

    /// Moves part of a uniquely held reservation into an independently cloneable lease.
    pub fn try_split_off(&mut self, bytes: u64) -> Result<Self, MemoryError> {
        if Arc::strong_count(&self.inner) != 1 {
            return Err(MemoryError::InvalidCommand(
                "cannot split a shared image-memory reservation",
            ));
        }
        let current = self.bytes();
        if bytes > current {
            return Err(MemoryError::ResourceLimit {
                resource: "image_memory_bytes",
                required: bytes,
                limit: current,
            });
        }
        self.inner.bytes.store(current - bytes, Ordering::Release);
        Ok(Self {
            inner: Arc::new(ReservationInner {
                budget: Arc::clone(&self.inner.budget),
                bytes: AtomicU64::new(bytes),
            }),
        })
    }
}

impl Drop for ReservationInner {
    fn drop(&mut self) {
        ImageMemoryBudget {
            inner: Arc::clone(&self.budget),
        }
        .release_raw(self.bytes.load(Ordering::Acquire));
    }
}

fn lock_mutation(inner: &BudgetInner) -> MutexGuard<'_, ()> {
    inner
        .mutation
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_mapping_charges_are_conservatively_granular_and_checked() {
        assert_eq!(protected_mapping_allocation_bytes(0), Some(0));
        assert_eq!(protected_mapping_allocation_bytes(1), Some(65_536));
        assert_eq!(protected_mapping_allocation_bytes(65_536), Some(65_536));
        assert_eq!(protected_mapping_allocation_bytes(65_537), Some(131_072));
        assert_eq!(protected_mapping_allocation_bytes(u64::MAX), None);
    }

    #[test]
    fn aggregate_reservations_cannot_cross_the_limit() {
        let budget = ImageMemoryBudget::new(100);
        let first = budget.try_reserve(60).unwrap();
        let error = budget.try_reserve(41).unwrap_err();
        assert!(matches!(
            error,
            MemoryError::ResourceLimit {
                resource: "image_memory_bytes",
                required: 101,
                limit: 100,
            }
        ));
        assert_eq!(first.bytes(), 60);
        assert_eq!(budget.in_use(), 60);
    }

    #[test]
    fn clones_retain_one_charge_until_the_last_owner_drops() {
        let budget = ImageMemoryBudget::new(100);
        let mut first = budget.try_reserve(80).unwrap();
        let clone = first.clone();
        assert!(matches!(
            first.try_resize(40),
            Err(MemoryError::InvalidCommand(
                "cannot resize a shared image-memory reservation"
            ))
        ));
        drop(first);
        assert_eq!(budget.in_use(), 80);
        drop(clone);
        assert_eq!(budget.in_use(), 0);
    }

    #[test]
    fn resize_and_split_preserve_exact_aggregate_accounting() {
        let budget = ImageMemoryBudget::new(100);
        let mut combined = budget.try_reserve(90).unwrap();
        let second = combined.try_split_off(30).unwrap();
        assert_eq!(
            (combined.bytes(), second.bytes(), budget.in_use()),
            (60, 30, 90)
        );
        combined.try_resize(40).unwrap();
        assert_eq!(budget.in_use(), 70);
        drop(second);
        assert_eq!(budget.in_use(), 40);
    }

    #[test]
    fn concurrent_reservations_never_overcommit() {
        let budget = ImageMemoryBudget::new(64);
        let start = Arc::new(std::sync::Barrier::new(9));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let budget = budget.clone();
            let start = Arc::clone(&start);
            threads.push(std::thread::spawn(move || {
                start.wait();
                budget.try_reserve(16).ok()
            }));
        }
        start.wait();
        let reservations = threads
            .into_iter()
            .filter_map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(reservations.len(), 4);
        assert_eq!(budget.in_use(), 64);
        assert_eq!(budget.high_water(), 64);
    }

    #[test]
    fn reloaded_limit_is_atomic_and_cannot_strand_live_reservations() {
        let budget = ImageMemoryBudget::new(100);
        let retained = budget.try_reserve(60).unwrap();
        assert!(matches!(
            budget.try_set_limit(59),
            Err(MemoryError::ResourceLimit {
                required: 60,
                limit: 59,
                ..
            })
        ));
        assert_eq!(budget.limit(), 100);
        budget.try_set_limit(60).unwrap();
        assert!(budget.try_reserve(1).is_err());
        drop(retained);
        budget.try_set_limit(1).unwrap();
        assert_eq!(budget.limit(), 1);
    }
}
