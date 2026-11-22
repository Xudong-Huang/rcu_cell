use core::cell::UnsafeCell;
use core::fmt;
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{HIGHER_MASK, LEADING_BITS, LOWER_MASK, REFCOUNT_MASK, UPDATE_MASK, UPDATE_REF_MASK};

#[inline]
fn ptr_to_addr<T: ?Sized>(ptr: *const T) -> usize {
    ptr.cast::<()>().expose_provenance()
}

/// A wrapper of the pointer to the inner Arc data
///
/// The storage has the size of a `*const T`: one word for a sized `T`, two for an unsized
/// one. The first word is the tagged address, the second word (unsized only) is the
/// pointer metadata (vtable or length) plus one, 0 means it is not set yet. It is set once
/// by the first value written and never changes.
pub(crate) struct LinkWrapper<T: ?Sized> {
    words: UnsafeCell<MaybeUninit<*const T>>,
}

impl<T: ?Sized> LinkWrapper<T> {
    const IS_THIN: bool = core::mem::size_of::<*const T>() == core::mem::size_of::<usize>();

    #[inline]
    pub(crate) const fn new() -> Self {
        LinkWrapper {
            words: UnsafeCell::new(MaybeUninit::zeroed()),
        }
    }

    // the tagged address word
    #[inline]
    fn ptr(&self) -> &AtomicUsize {
        unsafe { AtomicUsize::from_ptr(self.words.get().cast::<usize>()) }
    }

    // the metadata word, only exists for an unsized `T`
    #[inline]
    fn meta(&self) -> &AtomicUsize {
        debug_assert!(!Self::IS_THIN);
        unsafe { AtomicUsize::from_ptr(self.words.get().cast::<usize>().add(1)) }
    }

    // the metadata word of a fat pointer, the data address is the first word
    #[inline]
    fn meta_of(ptr: *const T) -> usize {
        let words = unsafe { core::mem::transmute_copy::<*const T, [*const (); 2]>(&ptr) };
        words[1].expose_provenance()
    }

    #[inline]
    fn opt_addr(ptr: Option<NonNull<T>>) -> usize {
        ptr.map_or(0, |p| ptr_to_addr(p.as_ptr()))
    }

    // rebuild a raw pointer from an address with the metadata of the link,
    // None if the metadata is needed but not set yet, so no invalid pointer is built
    #[inline]
    fn raw_at(&self, addr: usize) -> Option<*const T> {
        let thin: *const () = core::ptr::with_exposed_provenance(addr);
        if Self::IS_THIN {
            return Some(unsafe { core::mem::transmute_copy::<*const (), *const T>(&thin) });
        }
        let meta = self.meta().load(Ordering::Acquire).checked_sub(1)?;
        let words = [thin, core::ptr::with_exposed_provenance(meta)];
        Some(unsafe { core::mem::transmute_copy::<[*const (); 2], *const T>(&words) })
    }

    #[inline]
    fn ptr_at(&self, addr: usize) -> Option<NonNull<T>> {
        NonNull::new(self.raw_at(addr)? as *mut T)
    }

    // the metadata is set before the first address is published
    #[inline]
    fn addr_to_ptr(&self, addr: usize) -> Option<NonNull<T>> {
        if addr == 0 {
            return None;
        }
        let ptr = self.ptr_at(addr);
        debug_assert!(ptr.is_some());
        ptr
    }

    /// the dangling pointer of a `Weak`, None if the metadata is not known yet
    #[inline]
    pub(crate) fn dangling(&self) -> Option<NonNull<T>> {
        self.ptr_at(usize::MAX)
    }

    /// the first value fixes the pointer metadata (vtable or length), later ones must
    /// have the same, otherwise a reader would pair the new address with a wrong
    /// metadata, so panic. Vtable addresses are not guaranteed to be unique for a
    /// type, so this may panic for a valid value, but it never accepts a wrong one.
    #[inline]
    pub(crate) fn check_meta(&self, ptr: *const T) {
        if Self::IS_THIN {
            return;
        }
        // the stored metadata is shifted by one so 0 can mean "not set yet", a real
        // metadata may be 0 (an empty slice). `wrapping_add` is fine: only usize::MAX wraps
        // to 0, which a vtable address or slice length can never be. Read back with `checked_sub(1)`.
        let meta = Self::meta_of(ptr).wrapping_add(1);
        // the first value sets the metadata and it never changes, so in the common
        // case a plain load suffices; only the first write needs the compare-exchange
        let cur = self.meta().load(Ordering::Acquire);
        if cur != 0 {
            assert!(
                cur == meta,
                "the pointer metadata must be the same as the one the cell was created with"
            );
            return;
        }
        let cur = match self
            .meta()
            .compare_exchange(0, meta, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return,
            Err(cur) => cur,
        };
        assert!(
            cur == meta,
            "the pointer metadata must be the same as the one the cell was created with"
        );
    }

    #[inline]
    pub(crate) fn from_ptr(ptr: Option<NonNull<T>>) -> Self {
        let addr = Self::opt_addr(ptr);
        debug_assert!(addr & LOWER_MASK == 0);
        debug_assert!(addr & HIGHER_MASK == 0);
        // metadata is stored plus one, see `check_meta`
        let meta = match ptr {
            Some(p) if !Self::IS_THIN => Self::meta_of(p.as_ptr()).wrapping_add(1),
            _ => 0,
        };
        let link = Self::new();
        link.ptr().store(addr << LEADING_BITS, Ordering::Relaxed);
        if !Self::IS_THIN {
            link.meta().store(meta, Ordering::Relaxed);
        }
        link
    }

    pub(crate) unsafe fn compare_exchange(
        &self,
        current: Option<NonNull<T>>,
        new: Option<NonNull<T>>,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Option<NonNull<T>>, Option<NonNull<T>>> {
        let new_addr = Self::opt_addr(new);
        let new = new_addr << LEADING_BITS;

        let old_addr = Self::opt_addr(current);
        let old = old_addr << LEADING_BITS;

        let backoff = crossbeam_utils::Backoff::new();
        loop {
            match self.ptr().compare_exchange(old, new, success, failure) {
                Ok(_addr) => {
                    // the caller drops the old value, so order that drop after the
                    // release store that published it even if `success` is weaker
                    // than `Acquire`
                    core::sync::atomic::fence(Ordering::Acquire);
                    // rebuild the pointer from the stored metadata: the caller's
                    // pointer may carry a different length or vtable for the same
                    // address, and the old value must be dropped with the right one
                    return Ok(self.addr_to_ptr(old_addr));
                }
                Err(addr) => {
                    let addr = (addr & !REFCOUNT_MASK) >> LEADING_BITS;
                    // the failure may only be the reader count, in which case retry
                    if addr != old_addr {
                        return Err(self.addr_to_ptr(addr));
                    }
                    backoff.spin();
                }
            }
        }
    }

    pub(crate) fn update(&self, ptr: Option<NonNull<T>>) -> Option<NonNull<T>> {
        use Ordering::*;
        let addr = Self::opt_addr(ptr);
        debug_assert!(addr & LOWER_MASK == 0);
        debug_assert!(addr & HIGHER_MASK == 0);
        let new = addr << LEADING_BITS;
        let mut old = self.ptr().load(Relaxed) & !REFCOUNT_MASK;

        let backoff = crossbeam_utils::Backoff::new();
        // wait all reader release
        while let Err(addr) = self.ptr().compare_exchange_weak(old, new, Release, Relaxed) {
            old = addr & !REFCOUNT_MASK;
            backoff.spin();
        }

        core::sync::atomic::fence(Ordering::Acquire);
        let addr = old >> LEADING_BITS;
        self.addr_to_ptr(addr)
    }

    // this is only used after lock_read
    pub(crate) fn unlock_update(&self, ptr: Option<NonNull<T>>) -> Option<NonNull<T>> {
        use Ordering::*;
        let addr = Self::opt_addr(ptr);
        debug_assert!(addr & LOWER_MASK == 0);
        debug_assert!(addr & HIGHER_MASK == 0);
        let new = addr << LEADING_BITS;
        let mut old = self.ptr().load(Relaxed) & !UPDATE_REF_MASK | UPDATE_MASK;

        let backoff = crossbeam_utils::Backoff::new();
        // wait all reader release
        while let Err(addr) = self.ptr().compare_exchange_weak(old, new, Release, Relaxed) {
            old = addr & !UPDATE_REF_MASK | UPDATE_MASK;
            backoff.spin();
        }

        core::sync::atomic::fence(Ordering::Acquire);
        let addr = (old & !UPDATE_MASK) >> LEADING_BITS;
        self.addr_to_ptr(addr)
    }

    #[inline]
    pub(crate) fn is_none(&self) -> bool {
        self.ptr().load(Ordering::Relaxed) & !REFCOUNT_MASK == 0
    }

    #[inline]
    pub(crate) fn inc_ref(&self) -> Option<NonNull<T>> {
        let addr = self.ptr().fetch_add(1, Ordering::Acquire);
        let refs = addr & REFCOUNT_MASK;
        assert!(refs < REFCOUNT_MASK, "Too many references");
        let addr = (addr & !REFCOUNT_MASK) >> LEADING_BITS;
        self.addr_to_ptr(addr)
    }

    #[inline]
    pub(crate) fn get_ref(&self) -> Option<NonNull<T>> {
        let addr = self.ptr().load(Ordering::Acquire);
        let addr = (addr & !REFCOUNT_MASK) >> LEADING_BITS;
        self.addr_to_ptr(addr)
    }

    #[inline]
    pub(crate) fn dec_ref(&self) {
        self.ptr().fetch_sub(1, Ordering::Release);
    }

    // take the inner Arc for an update: set the update flag, which makes writers
    // wait, and return the current pointer; must be paired with unlock_update
    #[inline]
    pub(crate) fn lock_read(&self) -> Option<NonNull<T>> {
        use Ordering::*;

        let mut cur = self.ptr().load(Relaxed);

        let backoff = crossbeam_utils::Backoff::new();
        let old = loop {
            let old = cur & !UPDATE_MASK; // clear the update flag
            let new = cur | UPDATE_MASK; // set the update flag

            // checked on every retry, the count may have changed
            let refs = old & UPDATE_REF_MASK;
            assert!(refs < UPDATE_REF_MASK, "Too many references");

            match self.ptr().compare_exchange_weak(old, new, Release, Relaxed) {
                Ok(_) => break old,
                Err(c) => {
                    cur = c;
                    backoff.spin();
                }
            }
        };

        core::sync::atomic::fence(Ordering::Acquire);

        let addr = (old & !REFCOUNT_MASK) >> LEADING_BITS;
        self.addr_to_ptr(addr)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for LinkWrapper<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let ptr = self.get_ref();
        f.debug_struct("Link").field("ptr", &ptr).finish()
    }
}
