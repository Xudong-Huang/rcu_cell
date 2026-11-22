// With a lock free 128-bit atomic, the data address and the pointer metadata of an
// unsized `T` are updated together. Otherwise only the address is atomic, and the
// metadata is fixed once by the first value written.
//
// The 128-bit atomic is, in order of preference:
// - `core::sync::atomic::AtomicU128`: unstable (`integer_atomics`) and only on targets
//   with `target_has_atomic = "128"` (e.g. aarch64, s390x, and x86_64 on recent
//   nightlies), so it is used only when build.rs finds that the compiler and the
//   target support it (nightly).
// - our own `cmpxchg16b` based one on x86_64, only when the target feature is
//   statically enabled (e.g. `-C target-cpu=native` or `-C target-feature=+cmpxchg16b`)
//   or when build.rs finds that the build machine, which is also the target, supports it
//   and not under Miri. This works on stable.

// the layout of the tagged address word: the address is shifted left by `LEADING_BITS`,
// the low bits hold the reader count and the highest of them is the update flag
pub(super) const LEADING_BITS: usize = 8;
pub(super) const ALIGN_BITS: usize = 3;

pub(super) const LOWER_MASK: usize = (1 << ALIGN_BITS) - 1;
pub(super) const HIGHER_MASK: usize =
    !((1 << (usize::MAX.leading_ones() as usize - LEADING_BITS)) - 1);
pub(super) const REFCOUNT_MASK: usize = (1 << (LEADING_BITS + ALIGN_BITS)) - 1;
pub(super) const UPDATE_MASK: usize = 1 << (LEADING_BITS + ALIGN_BITS - 1);
pub(super) const UPDATE_REF_MASK: usize = REFCOUNT_MASK & !UPDATE_MASK;

#[cfg(rcu_cell_cx16)]
mod atomic128;

#[cfg(rcu_cell_wide)]
mod wide;
#[cfg(rcu_cell_wide)]
pub(crate) use wide::LinkWrapper;

#[cfg(not(rcu_cell_wide))]
mod narrow;
#[cfg(not(rcu_cell_wide))]
pub(crate) use narrow::LinkWrapper;

use core::cell::Cell;
use core::ptr::NonNull;

/// Exponential backoff for the retry loops: every `spin` call executes an
/// increasing number of `spin_loop` hints, up to 64, so two spinning threads
/// stop fighting over the cache line.
pub(crate) struct Backoff {
    step: Cell<u32>,
}

impl Backoff {
    #[inline]
    pub(crate) const fn new() -> Self {
        Backoff { step: Cell::new(0) }
    }

    #[inline]
    pub(crate) fn spin(&self) {
        const MAX_STEP: u32 = 6;
        let step = self.step.get().min(MAX_STEP);
        for _ in 0..1 << step {
            core::hint::spin_loop();
        }
        if step < MAX_STEP {
            self.step.set(step + 1);
        }
    }
}

/// Releases the writer lock when an update closure panics, so later writers
/// don't spin forever.
pub(crate) struct UnlockOnPanic<'a, T: ?Sized> {
    pub(crate) link: &'a LinkWrapper<T>,
    pub(crate) ptr: Option<NonNull<T>>,
}

impl<T: ?Sized> Drop for UnlockOnPanic<'_, T> {
    fn drop(&mut self) {
        self.link.unlock_update(self.ptr);
    }
}

/// Releases the reader pin when a read closure panics, so later writers don't
/// spin forever.
pub(crate) struct ReleasePin<'a, T: ?Sized> {
    pub(crate) link: &'a LinkWrapper<T>,
}

impl<T: ?Sized> Drop for ReleasePin<'_, T> {
    fn drop(&mut self) {
        self.link.dec_ref();
    }
}
