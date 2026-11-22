//! A minimal 128-bit atomic built on `cmpxchg16b` for stable Rust on x86_64, used when
//! `core::sync::atomic::AtomicU128` is not available. It is compiled when `cmpxchg16b`
//! is enabled at compile time or when `build.rs` detects it on the build machine (which
//! is also the target), so the binary needs a cpu with it; there is no runtime check
//! and no lock fallback. All operations are sequentially consistent.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

#[repr(C, align(16))]
pub(super) struct AtomicU128 {
    v: UnsafeCell<u128>,
}

unsafe impl Sync for AtomicU128 {}
unsafe impl Send for AtomicU128 {}

impl AtomicU128 {
    #[inline]
    pub(super) const fn new(v: u128) -> Self {
        AtomicU128 {
            v: UnsafeCell::new(v),
        }
    }

    // returns the previous value and whether the exchange happened
    #[inline]
    fn cas(&self, old: u128, new: u128) -> (u128, bool) {
        let dst = self.v.get();
        let (old_lo, old_hi) = (old as u64, (old >> 64) as u64);
        let (new_lo, new_hi) = (new as u64, (new >> 64) as u64);
        let (prev_lo, prev_hi): (u64, u64);
        let ok: u8;
        // rbx is reserved by LLVM, so it's swapped in and out around the instruction.
        // The destination is pinned to rdi, otherwise it could be allocated to a register
        // that is clobbered by the swap.
        unsafe {
            asm!(
                "xchg {rbx_tmp}, rbx",
                "lock cmpxchg16b xmmword ptr [rdi]",
                "mov rbx, {rbx_tmp}",
                "sete {ok}",
                in("rdi") dst,
                rbx_tmp = inout(reg) new_lo => _,
                ok = out(reg_byte) ok,
                in("rcx") new_hi,
                inout("rax") old_lo => prev_lo,
                inout("rdx") old_hi => prev_hi,
                options(nostack),
            );
        }
        ((prev_lo as u128) | ((prev_hi as u128) << 64), ok != 0)
    }

    // The two halves of the value as plain 64-bit atomics. The cell is `align(16)`
    // and little endian, so its storage words are naturally aligned `u64`s.
    //
    // Mixing 64-bit and 128-bit atomic accesses to the same bytes is not
    // guaranteed by the Rust memory model; it is by x86, where a locked
    // instruction excludes any other access to the cache line while it runs, and
    // by the unvalidated hint loads, which a following compare-exchange checks.
    // This type is only built for x86_64 with `cmpxchg16b`.
    #[inline]
    fn lo(&self) -> &AtomicU64 {
        // SAFETY: `v` is a live `u128`, `align(16)` covers a `u64`, and the
        // pointer is valid for the life of `self`
        unsafe { AtomicU64::from_ptr(self.v.get().cast::<u64>()) }
    }

    #[inline]
    fn hi(&self) -> &AtomicU64 {
        // SAFETY: as in `lo`, one word further in
        unsafe { AtomicU64::from_ptr(self.v.get().cast::<u64>().add(1)) }
    }

    /// the low word, which holds the tagged address and the reference count
    #[inline]
    pub(super) fn low_word(&self) -> usize {
        self.lo().load(Ordering::Relaxed) as usize
    }

    #[inline]
    pub(super) fn load(&self, _order: Ordering) -> u128 {
        // a failed (or no-op) compare-exchange returns the current value
        self.cas(0, 0).0
    }

    /// two plain loads, so it may be torn (the halves from different moments). It is
    /// only fit as the initial guess of a compare-exchange loop, which validates the
    /// whole value, and avoids the locked instruction of `load`.
    #[inline]
    pub(super) fn load_hint(&self) -> u128 {
        let (lo, hi) = (
            self.lo().load(Ordering::Relaxed),
            self.hi().load(Ordering::Relaxed),
        );
        (lo as u128) | ((hi as u128) << 64)
    }

    /// Adds to the low word with one locked 64-bit instruction instead of a
    /// 128-bit compare-exchange loop, and returns the previous whole value, with
    /// the high word read after the add.
    ///
    /// This is only valid for the reference count: it lives in the low word of
    /// the tagged address, and a small count cannot carry into the high word
    /// (the pointer metadata).
    ///
    /// The high word is read after the add, but it cannot have changed in
    /// between: after the add the count is at least one, and every 128-bit
    /// compare-exchange that writes a new high word (the metadata) expects the
    /// stored count to be zero, so none can succeed until the matching
    /// [`fetch_sub_low`] drops the count back. (`lock_read` does not expect a
    /// zero count, but it only sets the update flag of the low word and keeps
    /// the high word.) The high word is therefore the metadata paired with the
    /// returned low word, and an `Acquire` add keeps this load from moving
    /// before it.
    #[inline]
    pub(super) fn fetch_add_low(&self, val: u64, order: Ordering) -> u128 {
        let old_lo = self.lo().fetch_add(val, order);
        let old_hi = self.hi().load(Ordering::Relaxed);
        (old_lo as u128) | ((old_hi as u128) << 64)
    }

    /// Subtracts from the low word with one locked 64-bit instruction. Only
    /// valid for the reference count, see [`fetch_add_low`].
    #[inline]
    pub(super) fn fetch_sub_low(&self, val: u64, order: Ordering) {
        self.lo().fetch_sub(val, order);
    }

    #[inline]
    pub(super) fn compare_exchange(
        &self,
        current: u128,
        new: u128,
        _success: Ordering,
        _failure: Ordering,
    ) -> Result<u128, u128> {
        match self.cas(current, new) {
            (v, true) => Ok(v),
            (v, false) => Err(v),
        }
    }

    #[inline]
    pub(super) fn compare_exchange_weak(
        &self,
        current: u128,
        new: u128,
        success: Ordering,
        failure: Ordering,
    ) -> Result<u128, u128> {
        self.compare_exchange(current, new, success, failure)
    }
}

#[cfg(test)]
mod test {
    use super::AtomicU128;
    use core::sync::atomic::Ordering::SeqCst;

    #[test]
    fn test_ops() {
        let v = (7u128 << 64) | 5;
        let a = AtomicU128::new(v);
        assert_eq!(a.load(SeqCst), v);
        let n = (9u128 << 64) | 8;
        assert_eq!(a.compare_exchange(v, n, SeqCst, SeqCst), Ok(v));
        assert_eq!(a.load(SeqCst), n);
        assert_eq!(a.compare_exchange(v, 0, SeqCst, SeqCst), Err(n));
        // the low-word operations only touch the reference count
        assert_eq!(a.fetch_add_low(1, SeqCst), n);
        assert_eq!(a.load(SeqCst), n + 1);
        a.fetch_sub_low(2, SeqCst);
        assert_eq!(a.load(SeqCst), n - 1);
    }
}
