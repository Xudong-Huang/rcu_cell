#![doc = include_str!("../README.md")]
#![no_std]
#![cfg_attr(rcu_cell_atomic_u128, feature(integer_atomics))]

extern crate alloc;

mod link;
mod rcu_cell;
mod rcu_weak;

pub use rcu_cell::RcuCell;
pub use rcu_weak::RcuWeak;

// the tag bits and the shifts that pack them assume a 64-bit pointer, so only 64-bit
// platforms are supported
#[cfg(not(target_pointer_width = "64"))]
compile_error!("rcu_cell only supports 64-bit platforms");

#[cfg(test)]
mod test {
    extern crate std;
    use super::RcuCell;
    use super::RcuWeak;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::Barrier;

    // Sizes for the concurrency tests. Miri interprets every instruction and thread
    // switch, so it runs the same tests with a much smaller size; the native runs use
    // enough iterations for the threads to overlap.
    #[cfg(miri)]
    mod size {
        pub const READERS: usize = 1;
        pub const READER_READS: usize = 4;
        pub const CAS_ROUNDS: usize = 2;
        pub const WEAK_OPS: usize = 4;
        pub const CELL_OPS: u64 = 4;
        pub const DYN_SWAPS: u64 = 4;
    }
    #[cfg(not(miri))]
    mod size {
        pub const READERS: usize = 4;
        pub const READER_READS: usize = 200_000;
        pub const CAS_ROUNDS: usize = 20_000;
        pub const WEAK_OPS: usize = 5_000;
        pub const CELL_OPS: u64 = 2_000;
        pub const DYN_SWAPS: u64 = 20_000;
    }

    #[test]
    fn test_default() {
        let x = RcuCell::<u32>::default();
        assert!(x.read().is_none());
    }

    #[test]
    fn simple_drop() {
        static REF: AtomicUsize = AtomicUsize::new(0);
        struct Foo(usize);
        impl Foo {
            fn new(data: usize) -> Self {
                REF.fetch_add(data, Ordering::Relaxed);
                Foo(data)
            }
        }
        impl Drop for Foo {
            fn drop(&mut self) {
                REF.fetch_sub(self.0, Ordering::Relaxed);
            }
        }
        let a = RcuCell::new(Foo::new(10));
        let b = a.read().unwrap();
        assert_eq!(REF.load(Ordering::Relaxed), 10);
        drop(b);
        assert_eq!(REF.load(Ordering::Relaxed), 10);
        drop(a);
        assert_eq!(REF.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn single_thread() {
        let t = RcuCell::new(Some(10));
        let x = t.read();
        let y = t.read();
        t.take();
        let z = t.read();
        let a = z.clone();
        drop(t); // t can be dropped before reader
        assert_eq!(x.map(|v| *v), Some(10));
        assert_eq!(y.map(|v| *v), Some(10));
        assert_eq!(z.map(|v| *v), None);
        assert_eq!(a.map(|v| *v), None);
    }

    #[test]
    fn single_thread_clone() {
        let t = Arc::new(RcuCell::new(Some(10)));
        let t1 = t.clone();
        assert_eq!(t1.read().map(|v| *v), Some(10));
        t1.write(5);
        assert_eq!(t.read().map(|v| *v), Some(5));
    }

    #[test]
    fn test_rcu_update() {
        let t = RcuCell::new(Some(10));
        let old = t.update(|v| v.map(|x| **x + 1));
        assert_eq!(t.read().map(|v| *v), Some(11));
        assert_eq!(old.map(|v| *v), Some(10));
        let old = t.update(|v| match v {
            Some(x) if **x == 11 => None,
            _ => Some(42),
        });
        assert!(t.read().is_none());
        assert_eq!(old.map(|v| *v), Some(11));
    }

    #[test]
    fn test_is_none() {
        let t = RcuCell::new(10);
        assert!(!t.is_none());
        t.take();
        assert!(t.is_none());
    }

    #[test]
    fn test_clone_rcu_cell() {
        let t = Arc::new(RcuCell::new(Some(10)));
        let t1 = t.clone();
        let t2 = t.clone();
        let t3 = t.clone();
        t1.write(11);
        drop(t1);
        assert_eq!(t.read().map(|v| *v), Some(11));
        t2.write(12);
        drop(t2);
        assert_eq!(t.read().map(|v| *v), Some(12));
        t3.write(13);
        drop(t3);
        assert_eq!(t.read().map(|v| *v), Some(13));
    }

    #[test]
    fn test_rcu_reader() {
        let t = Arc::new(RcuCell::new(10));
        let t1 = t.clone();
        let t2 = t.clone();
        let t3 = t.clone();
        let d1 = t1.read().unwrap();
        let d3 = t3.read().unwrap();
        t1.write(11);
        let d2 = t2.read().unwrap();
        assert_ne!(d1, d2);
        assert_eq!(d1, d3);
        assert_ne!(d2, d3);
    }

    #[test]
    fn test_rcu_take() {
        let t = Arc::new(RcuCell::new(10));
        let t1 = t.clone();
        let t2 = t.clone();
        let d1 = t1.take().unwrap();
        assert_eq!(*d1, 10);
        assert_eq!(t1.read(), None);
        let d2 = t2.write(42);
        assert!(d2.is_none());
        let d3 = t2.read().unwrap();
        assert_eq!(*d3, 42);
    }

    #[test]
    fn test_with() {
        let t = RcuCell::new(10);
        assert_eq!(t.with(|v| v.map(|v| **v)), Some(10));

        // the borrow is confined to the closure, but an owned clone can be handed out
        let cloned = t.with(|v| v.cloned());
        assert_eq!(cloned.map(|v| *v), Some(10));

        let empty = RcuCell::<u32>::none();
        assert!(empty.with(|v| v.is_none()));

        let s: RcuCell<[u8]> = RcuCell::from(Arc::<[u8]>::from(&[1u8, 2, 3][..]));
        assert_eq!(s.with(|v| v.map(|v| v.len())), Some(3));
        // an empty unsized cell has no reference to lend
        let empty: RcuCell<[u8]> = RcuCell::none();
        assert!(empty.with(|v| v.is_none()));
    }

    // a panic in the with closure must release the reader pin
    #[test]
    fn test_with_panic_releases_pin() {
        let c = RcuCell::new(1);
        let r = catch_unwind(AssertUnwindSafe(|| c.with(|_| -> () { panic!("boom") })));
        assert!(r.is_err());
        // a leaked reader pin would make this write spin forever
        assert_eq!(c.write(2).map(|v| *v), Some(1));
        assert_eq!(c.with(|v| v.map(|v| **v)), Some(2));
    }

    #[test]
    fn test_arc_eq() {
        let t = RcuCell::new(10);
        let v = t.read().unwrap();
        assert!(t.arc_eq(&v));
        t.write(11);
        assert!(!t.arc_eq(&v));
        let t1 = RcuCell::from(v.clone());
        assert!(t1.arc_eq(&v));
        let v2 = t.write(v);
        let t2 = RcuCell::from(v2.clone());
        assert!(RcuCell::ptr_eq(&t, &t1));
        assert!(t2.arc_eq(v2.as_ref().unwrap()));
    }

    #[test]
    fn cas_test() {
        use Ordering::SeqCst;

        let a = RcuCell::new(1234);

        let curr = a.read();
        let res1 = a
            .compare_exchange(curr.as_ref(), None, SeqCst, SeqCst)
            .unwrap();
        // the old value comes back owned, equal to the caller's current
        assert_eq!(res1.as_deref(), curr.as_deref());
        assert!(a.is_none());
        let other = Arc::new(5678);
        let res2 = a.compare_exchange(res1.as_ref(), Some(other.clone()), SeqCst, SeqCst);
        // a failed exchange hands the caller's `new` back, not the cell's value
        let err = res2.err().unwrap().unwrap();
        assert!(Arc::ptr_eq(&err, &other));

        let res2 = a.compare_exchange(None, Some(Arc::new(5678)), SeqCst, SeqCst);
        assert!(res2.is_ok());
        assert!(res2.unwrap().is_none());
        assert_eq!(a.read().map(|v| *v), Some(5678));
    }

    #[test]
    fn cas_raw_test() {
        use Ordering::SeqCst;

        let a = RcuCell::new(1234);

        let curr = a.read().unwrap();
        let res1 = a
            .compare_exchange_raw(&*curr, None, SeqCst, SeqCst)
            .unwrap();
        // the old value comes back owned, equal to the caller's current
        assert_eq!(res1.as_deref(), Some(curr.as_ref()));
        assert!(a.is_none());

        // the old pointer is stale now, and a failed exchange hands the
        // caller's `new` back, not the cell's value
        let other = Arc::new(5678);
        let err = a
            .compare_exchange_raw(&*curr, Some(other.clone()), SeqCst, SeqCst)
            .unwrap_err()
            .unwrap();
        assert!(Arc::ptr_eq(&err, &other));

        // a null pointer matches an empty cell
        let res = a.compare_exchange_raw(core::ptr::null(), Some(Arc::new(5678)), SeqCst, SeqCst);
        assert!(res.is_ok());
        assert!(res.unwrap().is_none());
        assert_eq!(a.read().map(|v| *v), Some(5678));
    }

    #[test]
    fn cas_weak_test() {
        use alloc::sync::Weak;
        use Ordering::SeqCst;

        let a = Arc::new(1234);
        let b = Arc::new(5678);
        let w = RcuWeak::from(Arc::downgrade(&a));

        let curr = w.read();
        let new = Arc::downgrade(&b);
        // the old weak comes back owned and still points at the old value
        let old = w
            .compare_exchange(&curr, new.clone(), SeqCst, SeqCst)
            .ok()
            .unwrap();
        assert!(Weak::ptr_eq(&old, &curr));
        assert!(Arc::ptr_eq(&w.upgrade().unwrap(), &b));

        // the old pointer is stale now
        assert!(w
            .compare_exchange(&curr, Weak::new(), SeqCst, SeqCst)
            .is_err());
        // the cell is not empty, a dangling current does not match
        let dangling: Weak<i32> = Weak::new();
        assert!(w
            .compare_exchange(&dangling, Weak::new(), SeqCst, SeqCst)
            .is_err());

        // a failed exchange hands the caller's `new` back, even a dangling one
        let err = w
            .compare_exchange(&dangling, new.clone(), SeqCst, SeqCst)
            .err()
            .unwrap();
        assert!(Weak::ptr_eq(&err, &new));
        let err = w
            .compare_exchange(&dangling, dangling.clone(), SeqCst, SeqCst)
            .err()
            .unwrap();
        assert!(Weak::ptr_eq(&err, &dangling));

        let cur = w.read();
        // a dangling `new` clears the cell
        assert!(w
            .compare_exchange(&cur, dangling.clone(), SeqCst, SeqCst)
            .is_ok());
        assert!(w.upgrade().is_none());

        // an empty cell matches a dangling weak...
        let old = w
            .compare_exchange(&dangling, new.clone(), SeqCst, SeqCst)
            .ok()
            .unwrap();
        assert!(Weak::ptr_eq(&old, &dangling));
        assert!(Arc::ptr_eq(&w.upgrade().unwrap(), &b));
        // ...and so does the dangling weak `read` returns once empty
        assert!(w.take().upgrade().is_some());
        let res = w.compare_exchange(&dangling, dangling.clone(), SeqCst, SeqCst);
        assert!(res.is_ok());
        assert!(w.upgrade().is_none());

        let a2 = Arc::new(42);
        let new2 = Arc::downgrade(&a2);
        let cur = w.read();
        assert!(w.compare_exchange(&cur, new2, SeqCst, SeqCst).is_ok());
        assert_eq!(w.upgrade().map(|v| *v), Some(42));
    }

    #[test]
    fn cas_weak_raw_test() {
        use alloc::sync::Weak;
        use Ordering::SeqCst;

        let a = Arc::new(1234);
        let b = Arc::new(5678);
        let w = RcuWeak::from(Arc::downgrade(&a));

        let curr = w.read();
        let new = Arc::downgrade(&b);
        // the old weak comes back owned and still points at the old value
        let old = w
            .compare_exchange_raw(curr.as_ptr(), new.clone(), SeqCst, SeqCst)
            .ok()
            .unwrap();
        assert!(Weak::ptr_eq(&old, &curr));
        assert!(Arc::ptr_eq(&w.upgrade().unwrap(), &b));

        // the old pointer is stale now, and the failed `new` is handed back
        let err = w
            .compare_exchange_raw(curr.as_ptr(), new.clone(), SeqCst, SeqCst)
            .err()
            .unwrap();
        assert!(Weak::ptr_eq(&err, &new));

        // an empty cell matches a dangling weak
        assert!(w.take().upgrade().is_some());
        let dangling: Weak<i32> = Weak::new();
        let old = w
            .compare_exchange_raw(dangling.as_ptr(), dangling.clone(), SeqCst, SeqCst)
            .ok()
            .unwrap();
        assert!(Weak::ptr_eq(&old, &dangling));
        assert!(w.upgrade().is_none());
    }

    #[test]
    fn test_rcu_weak_update() {
        use alloc::sync::Weak;

        let a = Arc::new(10);
        let b = Arc::new(11);
        let w = RcuWeak::from(Arc::downgrade(&a));

        // the closure borrows the old weak and stores a different one
        let old = w
            .update(|v| {
                assert_eq!(v.unwrap().upgrade().map(|v| *v), Some(10));
                Some(Arc::downgrade(&b))
            })
            .unwrap();
        assert_eq!(old.upgrade().map(|v| *v), Some(10));
        assert_eq!(w.upgrade().map(|v| *v), Some(11));

        // returning `None` clears the cell
        let old = w.update(|v| {
            assert_eq!(v.unwrap().upgrade().map(|v| *v), Some(11));
            None::<Weak<i32>>
        });
        assert_eq!(old.unwrap().upgrade().map(|v| *v), Some(11));
        assert!(w.upgrade().is_none());
        // the next closure sees an empty cell
        assert!(w.update(|v| v.cloned()).is_none());
        assert!(w.upgrade().is_none());
    }

    #[test]
    fn test_weak_update_panic_unlocks() {
        use alloc::sync::Weak;

        let a = Arc::new(1);
        let w = RcuWeak::from(Arc::downgrade(&a));
        let r = catch_unwind(AssertUnwindSafe(|| {
            w.update(|_| -> Option<Weak<i32>> { panic!("boom") })
        }));
        assert!(r.is_err());
        // the old value is kept and the cell is still usable
        assert_eq!(w.upgrade().map(|v| *v), Some(1));
        let b = Arc::new(2);
        assert_eq!(w.write(Arc::downgrade(&b)).upgrade().map(|v| *v), Some(1));
        assert_eq!(w.upgrade().map(|v| *v), Some(2));
    }

    // Miri gives every unsizing its own vtable, which the fallback exact vtable check rejects
    #[cfg(not(miri))]
    #[test]
    fn test_unsized() {
        trait B: Send + Sync {
            fn id(&self) -> u32;
        }
        struct A(u32);
        impl B for A {
            fn id(&self) -> u32 {
                self.0
            }
        }
        fn mk(v: u32) -> Arc<dyn B> {
            Arc::new(A(v))
        }
        let c: RcuCell<dyn B> = RcuCell::from(mk(7));
        assert_eq!(c.read().unwrap().id(), 7);
        let old = c.write(mk(8)).unwrap();
        assert_eq!(old.id(), 7);
        assert_eq!(c.read().unwrap().id(), 8);
        assert!(c.take().is_some());
        assert!(c.is_none());
        assert!(c.read().is_none());

        let s: RcuCell<[u8]> = RcuCell::from(Arc::<[u8]>::from(&[1u8, 2, 3][..]));
        assert_eq!(&*s.read().unwrap(), &[1, 2, 3]);
    }

    // Miri gives every unsizing its own vtable, which the fallback exact vtable check rejects
    #[cfg(not(miri))]
    #[test]
    fn test_unsized_weak() {
        use alloc::sync::Weak;
        trait B: Send + Sync {
            fn id(&self) -> u32;
        }
        struct A(u32);
        impl B for A {
            fn id(&self) -> u32 {
                self.0
            }
        }
        fn mk(v: u32) -> Arc<dyn B> {
            Arc::new(A(v))
        }
        let a1 = mk(1);
        let a2 = mk(2);
        let w: RcuWeak<dyn B> = RcuWeak::from(Arc::downgrade(&a1));
        assert_eq!(w.upgrade().unwrap().id(), 1);
        assert!(w.arc_eq(&a1));
        let old = w.write_arc(&a2);
        assert_eq!(old.upgrade().unwrap().id(), 1);
        assert_eq!(w.upgrade().unwrap().id(), 2);
        assert!(w.take().upgrade().is_some());
        assert!(w.upgrade().is_none());
        assert!(w.read().upgrade().is_none());
        w.write_arc(&a1);
        assert_eq!(w.upgrade().unwrap().id(), 1);
        drop(a1);
        assert!(w.upgrade().is_none());

        let dangling: Weak<dyn B> = Weak::<A>::new();
        let w2: RcuWeak<dyn B> = RcuWeak::from(dangling);
        assert!(w2.upgrade().is_none());
    }

    trait Id: Send + Sync {
        fn id(&self) -> u32;
    }
    struct Small(u32);
    struct Big(u32, u64);
    impl Id for Small {
        fn id(&self) -> u32 {
            self.0
        }
    }
    impl Id for Big {
        fn id(&self) -> u32 {
            let _ = self.1;
            self.0 + 100
        }
    }

    // all the `Small` values are coerced in this one function, so they share a single
    // vtable address, which the narrow link requires
    #[inline(never)]
    fn small_id(v: u32) -> Arc<dyn Id> {
        Arc::new(Small(v))
    }

    /// whether unsized values with different pointer metadata can be swapped in a cell
    const WIDE_ATOMIC: bool = cfg!(rcu_cell_wide);

    #[test]
    fn test_cell_slice_len_changed() {
        let c: RcuCell<[u8]> = RcuCell::from(Arc::<[u8]>::from(&[1u8, 2, 3][..]));
        let short = Arc::<[u8]>::from(&[4u8, 5][..]);
        if !WIDE_ATOMIC {
            let r = catch_unwind(AssertUnwindSafe(|| c.write(short)));
            assert!(r.is_err());
            assert_eq!(&*c.read().unwrap(), &[1, 2, 3]);
            return;
        }
        let old = c.write(short).unwrap();
        assert_eq!(&*old, &[1, 2, 3]);
        assert_eq!(&*c.read().unwrap(), &[4, 5]);
        assert_eq!(&*c.take().unwrap(), &[4, 5]);
        assert!(c.read().is_none());
        c.write(Arc::<[u8]>::from(&[9u8][..]));
        assert_eq!(&*c.read().unwrap(), &[9]);
    }

    #[test]
    fn test_cell_dyn_swap_implementors() {
        let c: RcuCell<dyn Id> = RcuCell::from(Arc::new(Small(1)) as Arc<dyn Id>);
        assert_eq!(c.read().unwrap().id(), 1);
        if !WIDE_ATOMIC {
            // writes with a different vtable are rejected, never accepted
            let r = catch_unwind(AssertUnwindSafe(|| {
                c.write(Arc::new(Big(2, 3)) as Arc<dyn Id>)
            }));
            assert!(r.is_err());
            let r = catch_unwind(AssertUnwindSafe(|| {
                c.update(|_| Some(Arc::new(Big(2, 3)) as Arc<dyn Id>))
            }));
            assert!(r.is_err());
            assert_eq!(c.read().unwrap().id(), 1);
            return;
        }
        assert_eq!(c.write(Arc::new(Big(2, 3)) as Arc<dyn Id>).unwrap().id(), 1);
        assert_eq!(c.read().unwrap().id(), 102);
        let old = c.update(|old| {
            assert_eq!(old.unwrap().id(), 102);
            Some(Arc::new(Small(5)) as Arc<dyn Id>)
        });
        assert_eq!(old.unwrap().id(), 102);
        assert_eq!(c.read().unwrap().id(), 5);
        assert!(c.take().is_some());
        assert!(c.read().is_none());
        c.write(Arc::new(Big(7, 7)) as Arc<dyn Id>);
        assert_eq!(c.read().unwrap().id(), 107);
    }

    #[test]
    fn test_unsized_none() {
        let c: RcuCell<dyn Id> = RcuCell::none();
        assert!(c.is_none());
        assert!(c.read().is_none());
        assert!(c.take().is_none());
        let d: RcuCell<[u8]> = RcuCell::default();
        assert!(d.read().is_none());
        assert!(d.write(Arc::<[u8]>::from(&[1u8, 2][..])).is_none());
        assert_eq!(&*d.read().unwrap(), &[1, 2]);
        assert!(d.take().is_some());
        assert!(d.read().is_none());

        // the first write decides the metadata
        assert!(c.write(Arc::new(Big(1, 2)) as Arc<dyn Id>).is_none());
        assert_eq!(c.read().unwrap().id(), 101);
        if !WIDE_ATOMIC {
            let r = catch_unwind(AssertUnwindSafe(|| {
                c.write(Arc::new(Small(1)) as Arc<dyn Id>)
            }));
            assert!(r.is_err());
        } else {
            c.write(Arc::new(Small(1)) as Arc<dyn Id>);
            assert_eq!(c.read().unwrap().id(), 1);
        }

        let w: RcuWeak<dyn Id> = RcuWeak::new();
        assert!(w.upgrade().is_none());
        let a = Arc::new(Small(3)) as Arc<dyn Id>;
        w.write_arc(&a);
        assert_eq!(w.upgrade().unwrap().id(), 3);
        assert!(w.take().upgrade().is_some());
        assert!(w.upgrade().is_none());
        let w2: RcuWeak<[u8]> = RcuWeak::default();
        assert!(w2.upgrade().is_none());
    }

    #[test]
    fn test_cell_dyn_compare_exchange() {
        use Ordering::SeqCst;
        let c: RcuCell<dyn Id> = RcuCell::from(Arc::new(Small(1)) as Arc<dyn Id>);
        let cur = c.read().unwrap();
        let new = Arc::new(Big(2, 3)) as Arc<dyn Id>;
        if !WIDE_ATOMIC {
            let r = catch_unwind(AssertUnwindSafe(|| {
                c.compare_exchange(Some(&cur), Some(new.clone()), SeqCst, SeqCst)
            }));
            assert!(r.is_err());
            assert_eq!(c.read().unwrap().id(), 1);
            return;
        }
        let old = c
            .compare_exchange(Some(&cur), Some(new.clone()), SeqCst, SeqCst)
            .ok()
            .unwrap()
            .unwrap();
        // the old value comes back owned, with the stored metadata
        assert_eq!(old.id(), 1);
        assert_eq!(c.read().unwrap().id(), 102);
        assert!(c.arc_eq(&new));
        // the old pointer is stale now
        assert!(c
            .compare_exchange(Some(&cur), None, SeqCst, SeqCst)
            .is_err());
        assert!(c.compare_exchange(Some(&new), None, SeqCst, SeqCst).is_ok());
        assert!(c.is_none());
    }

    #[test]
    fn test_weak_dyn_compare_exchange() {
        use Ordering::SeqCst;
        let a = Arc::new(Small(1)) as Arc<dyn Id>;
        let b = Arc::new(Big(2, 3)) as Arc<dyn Id>;
        let w = RcuWeak::from(Arc::downgrade(&a));
        let cur = w.read();
        let new = Arc::downgrade(&b);
        if !WIDE_ATOMIC {
            let r = catch_unwind(AssertUnwindSafe(|| {
                w.compare_exchange(&cur, new.clone(), SeqCst, SeqCst)
            }));
            assert!(r.is_err());
            assert_eq!(w.upgrade().unwrap().id(), 1);
            return;
        }
        let old = w
            .compare_exchange(&cur, new.clone(), SeqCst, SeqCst)
            .ok()
            .unwrap();
        // the old weak comes back owned and still upgrades to the old value
        assert_eq!(old.upgrade().unwrap().id(), 1);
        assert_eq!(w.upgrade().unwrap().id(), 102);
        assert!(w.arc_eq(&b));
        // the old pointer is stale now
        assert!(w
            .compare_exchange(&cur, new.clone(), SeqCst, SeqCst)
            .is_err());
        // empty the cell so `read` hands out a dangling weak with the stored metadata
        let held = w.take();
        let dangling = w.read();
        // an empty cell matches the dangling weak...
        assert!(w.compare_exchange(&dangling, held, SeqCst, SeqCst).is_ok());
        // ...and a dangling `new` clears it
        let cur = w.read();
        assert!(w.compare_exchange(&cur, dangling, SeqCst, SeqCst).is_ok());
        assert!(w.upgrade().is_none());
    }

    #[test]
    fn test_weak_dyn_swap_implementors() {
        let a = Arc::new(Small(1)) as Arc<dyn Id>;
        let b = Arc::new(Big(2, 3)) as Arc<dyn Id>;
        let w = RcuWeak::from(Arc::downgrade(&a));
        assert_eq!(w.upgrade().unwrap().id(), 1);
        if !WIDE_ATOMIC {
            let r = catch_unwind(AssertUnwindSafe(|| w.write(Arc::downgrade(&b))));
            assert!(r.is_err());
            assert_eq!(w.upgrade().unwrap().id(), 1);
            return;
        }
        w.write(Arc::downgrade(&b));
        assert_eq!(w.upgrade().unwrap().id(), 102);
        w.write_arc(&a);
        assert_eq!(w.upgrade().unwrap().id(), 1);
    }

    // Miri gives every unsizing its own vtable, which the narrow link rejects
    #[test]
    #[cfg_attr(
        all(miri, not(rcu_cell_wide)),
        ignore = "Miri gives every unsizing its own vtable"
    )]
    fn test_dyn_concurrent_swap() {
        extern crate std;
        const N: u64 = size::DYN_SWAPS;
        let c: Arc<RcuCell<dyn Id>> = Arc::new(RcuCell::from(small_id(1)));
        let writer = {
            let c = c.clone();
            std::thread::spawn(move || {
                for i in 0..N {
                    // the narrow link only accepts values with the metadata it was
                    // created with, the wide link can switch implementors
                    if WIDE_ATOMIC && i % 2 == 0 {
                        c.write(Arc::new(Big(1, i)) as Arc<dyn Id>);
                    } else {
                        c.write(small_id(1));
                    }
                }
            })
        };
        let readers: std::vec::Vec<_> = (0..3)
            .map(|_| {
                let c = c.clone();
                std::thread::spawn(move || {
                    for _ in 0..N {
                        // a torn address/vtable pair would return a wrong id or crash
                        let id = c.read().unwrap().id();
                        if WIDE_ATOMIC {
                            assert!(id == 1 || id == 101);
                        } else {
                            assert_eq!(id, 1);
                        }
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for r in readers {
            r.join().unwrap();
        }
    }

    #[test]
    fn test_sized_cell_size() {
        // a sized cell is a single word, only an unsized one carries the metadata
        #[cfg(not(rcu_cell_wide))]
        {
            assert_eq!(core::mem::size_of::<RcuCell<u32>>(), 8);
            assert_eq!(core::mem::size_of::<RcuWeak<u32>>(), 8);
            assert_eq!(core::mem::size_of::<RcuCell<dyn core::any::Any>>(), 16);
        }
        // the link is a union with the 128-bit atomic, so every cell has its size
        #[cfg(rcu_cell_wide)]
        {
            assert_eq!(core::mem::size_of::<RcuCell<u32>>(), 16);
            assert_eq!(core::mem::size_of::<RcuWeak<u32>>(), 16);
            assert_eq!(core::mem::size_of::<RcuCell<dyn core::any::Any>>(), 16);
        }
    }

    // a compare_exchange with the right `current` must not fail only because readers
    // hold the cell at that moment
    #[test]
    fn test_compare_exchange_with_readers() {
        use Ordering::SeqCst;
        let c = Arc::new(RcuCell::new(1u32));
        // the readers are bounded so the test stays fast under Miri; natively they
        // are busy for longer than the compare-exchange loop below
        let readers: std::vec::Vec<_> = (0..size::READERS)
            .map(|_| {
                let c = c.clone();
                std::thread::spawn(move || {
                    for _ in 0..size::READER_READS {
                        let _ = c.read();
                    }
                })
            })
            .collect();
        for i in 0..size::CAS_ROUNDS {
            let cur = c.read().unwrap();
            let new = Arc::new(i as u32);
            // nobody else writes, so it always succeeds
            let r = c.compare_exchange(Some(&cur), Some(new), SeqCst, SeqCst);
            assert!(r.is_ok(), "spurious compare_exchange failure at {i}");
        }
        for r in readers {
            r.join().unwrap();
        }
    }

    // a panic in the update closure must not leave the cell locked
    #[test]
    fn test_update_panic_unlocks() {
        let c = RcuCell::new(1);
        let r = catch_unwind(AssertUnwindSafe(|| {
            c.update(|_| -> Option<i32> { panic!("boom") })
        }));
        assert!(r.is_err());
        // the old value is kept and the cell is still usable
        assert_eq!(c.read().map(|v| *v), Some(1));
        assert_eq!(c.write(2).map(|v| *v), Some(1));
        assert_eq!(c.update(|v| v.map(|v| **v + 1)).map(|v| *v), Some(2));
        assert_eq!(c.read().map(|v| *v), Some(3));
    }

    struct Value {
        blockers: Option<(Arc<Barrier>, Arc<Barrier>)>,
    }

    impl Drop for Value {
        fn drop(&mut self) {
            if let Some((started, resume)) = &self.blockers {
                // park the drop so a concurrent writer sees the published pointer
                started.wait();
                resume.wait();
            }
        }
    }

    fn plain() -> Value {
        Value { blockers: None }
    }

    #[test]
    fn cell_owns_the_new_ref_before_publishing_it() {
        let started = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        let cell = RcuCell::from(Arc::new(Value {
            blockers: Some((started.clone(), resume.clone())),
        }));

        let new = Arc::new(plain());
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let cur = cell.read();
                let res = cell.compare_exchange(
                    cur.as_ref(),
                    Some(new.clone()),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                assert!(res.is_ok());
            });
            // the old value is being dropped by the caller, so the new pointer is
            // published
            started.wait();
            // a concurrent writer takes the new value over, the cell must already
            // own the ref it was handed even though its caller still holds the old
            // value
            let swapped = cell.write(plain());
            let count = Arc::strong_count(&new);
            resume.wait();
            handle.join().unwrap();
            // the caller's `new` plus the one the cell owns
            assert_eq!(count, 2);
            drop(swapped);
        });

        assert!(cell.read().is_some());
    }

    #[test]
    fn compare_exchange_returns_the_value_with_the_stored_metadata() {
        let value: Arc<[u8]> = Arc::from(&[1u8, 2, 3][..]);
        let cell = RcuCell::from(value);
        let cur = cell.read().unwrap();

        let old = cell
            .compare_exchange(Some(&cur), None, Ordering::SeqCst, Ordering::SeqCst)
            .unwrap()
            .unwrap();
        // the returned value carries the stored metadata (length 3), so it is
        // released with the right layout
        assert_eq!(&*old, &[1u8, 2, 3][..]);
        assert!(cell.read().is_none());
    }

    #[test]
    fn test_from_option() {
        let c: RcuCell<u32> = RcuCell::from(None::<Arc<u32>>);
        assert!(c.is_none());
        assert!(c.read().is_none());

        let a = Arc::new(3u32);
        let c: RcuCell<u32> = RcuCell::from(Some(a.clone()));
        assert!(c.arc_eq(&a));
        assert_eq!(c.read().map(|v| *v), Some(3));
    }

    #[test]
    fn test_new_none() {
        let c: RcuCell<u32> = RcuCell::new(None);
        assert!(c.is_none());
        assert!(c.read().is_none());
        assert!(c.take().is_none());
    }

    // guards the narrow CI rows: a stale build script must not silently test the
    // wide link while claiming to test the fallback
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn test_forced_narrow_is_active() {
        let forced =
            std::env::var("RCU_CELL_FORCE_NARROW").is_ok_and(|v| !v.is_empty() && v != "0");
        if forced || cfg!(feature = "narrow") {
            assert!(
                !cfg!(rcu_cell_wide),
                "narrow was requested but the wide link was built"
            );
            assert_eq!(core::mem::size_of::<RcuCell<u32>>(), 8);
        }
    }

    #[test]
    fn test_into_arc() {
        let c = RcuCell::new(5u32);
        let a = c.into_arc().unwrap();
        assert_eq!(*a, 5);
        // the cell's ref is transferred, not cloned
        assert_eq!(Arc::strong_count(&a), 1);

        let c = RcuCell::<u32>::none();
        assert!(c.into_arc().is_none());

        // the metadata of an unsized value is carried out of the cell
        let c: RcuCell<[u8]> = RcuCell::from(Arc::<[u8]>::from(&[1u8, 2, 3][..]));
        let a = c.into_arc().unwrap();
        assert_eq!(&*a, &[1u8, 2, 3][..]);
        assert_eq!(Arc::strong_count(&a), 1);
    }

    #[test]
    fn test_into_weak() {
        let a = Arc::new(5u32);
        let w: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&a));
        let weak = w.into_weak();
        assert_eq!(weak.upgrade().as_deref(), Some(&5));
        // the cell's weak ref is transferred, not cloned
        assert_eq!(Arc::weak_count(&a), 1);
        drop(weak);
        assert_eq!(Arc::weak_count(&a), 0);

        let w: RcuWeak<u32> = RcuWeak::new();
        assert!(w.into_weak().upgrade().is_none());

        let b: Arc<[u8]> = Arc::from(&[1u8, 2][..]);
        let w: RcuWeak<[u8]> = RcuWeak::from(Arc::downgrade(&b));
        let weak = w.into_weak();
        assert_eq!(&*weak.upgrade().unwrap(), &[1u8, 2][..]);
    }

    #[test]
    fn test_weak_eq_and_ptr_eq() {
        let a = Arc::new(1u32);
        let b = Arc::new(2u32);
        let wa = Arc::downgrade(&a);
        let w1 = RcuWeak::from(wa.clone());
        let w2 = RcuWeak::from(wa.clone());
        assert!(w1.weak_eq(&wa));
        assert!(RcuWeak::ptr_eq(&w1, &w2));

        let wb: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&b));
        assert!(!w1.weak_eq(&Arc::downgrade(&b)));
        assert!(!RcuWeak::ptr_eq(&w1, &wb));

        // two empty cells carry the same (no) pointer
        let e1: RcuWeak<u32> = RcuWeak::new();
        let e2: RcuWeak<u32> = RcuWeak::new();
        assert!(RcuWeak::ptr_eq(&e1, &e2));
        assert!(!w1.weak_eq(&alloc::sync::Weak::new()));
    }

    #[test]
    fn test_weak_with() {
        let a = Arc::new(10);
        let w: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&a));
        assert_eq!(w.with(|v| v.map(|v| v.strong_count())), Some(1));

        // the borrow is confined to the closure, but an owned weak can be handed out
        let cloned = w.with(|v| v.cloned()).unwrap();
        assert_eq!(Arc::weak_count(&a), 2);
        drop(cloned);
        assert_eq!(Arc::weak_count(&a), 1);

        let empty: RcuWeak<u32> = RcuWeak::new();
        assert!(empty.with(|v| v.is_none()));

        // unlike `read`, `with` works on an empty unsized cell without metadata
        let empty: RcuWeak<dyn Id> = RcuWeak::new();
        assert!(empty.with(|v| v.is_none()));

        let s: Arc<[u8]> = Arc::from(&[1u8, 2, 3][..]);
        let w: RcuWeak<[u8]> = RcuWeak::from(Arc::downgrade(&s));
        assert_eq!(w.with(|v| v.map(|v| v.strong_count())), Some(1));
        // an owned unsized weak can be handed out too
        assert_eq!(
            w.with(|v| v.cloned()).unwrap().upgrade().map(|v| v.len()),
            Some(3)
        );
    }

    // a panic in the weak with closure must release the reader pin
    #[test]
    fn test_weak_with_panic_releases_pin() {
        let a = Arc::new(1);
        let w: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&a));
        let r = catch_unwind(AssertUnwindSafe(|| w.with(|_| -> () { panic!("boom") })));
        assert!(r.is_err());
        // a leaked reader pin would make this write spin forever
        let b = Arc::new(2);
        assert!(w.write(Arc::downgrade(&b)).upgrade().is_some());
        assert_eq!(w.upgrade().map(|v| *v), Some(2));
    }

    #[test]
    fn test_compare_exchange_err_none() {
        use Ordering::SeqCst;
        let c = RcuCell::new(1u32);
        // the cell is not empty, so a `None` current fails and `None` comes back
        assert!(matches!(
            c.compare_exchange(None, None, SeqCst, SeqCst),
            Err(None)
        ));
        assert_eq!(c.read().map(|v| *v), Some(1));

        // an empty cell matches `None`, so the empty exchange succeeds
        c.take();
        assert!(matches!(
            c.compare_exchange(None, None, SeqCst, SeqCst),
            Ok(None)
        ));
        assert!(c.is_none());
    }

    #[test]
    fn test_compare_exchange_orderings() {
        use Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst};
        let c = RcuCell::new(1u32);
        let orderings = [
            (Relaxed, Relaxed),
            (Acquire, Relaxed),
            (Release, Relaxed),
            (AcqRel, Acquire),
            (SeqCst, SeqCst),
        ];
        for (success, failure) in orderings {
            let cur = c.read().unwrap();
            let next = *cur + 1;
            let old = c
                .compare_exchange(Some(&cur), Some(Arc::new(next)), success, failure)
                .ok()
                .unwrap()
                .unwrap();
            assert_eq!(*old, *cur);
            assert_eq!(c.read().map(|v| *v), Some(next));
        }
    }

    #[test]
    fn test_debug() {
        let c = RcuCell::new(1u32);
        assert!(std::format!("{:?}", c).contains("Link"));
        let a = Arc::new(2u32);
        let w = RcuWeak::from(Arc::downgrade(&a));
        assert!(std::format!("{:?}", w).contains("Link"));
    }

    // an empty unsized weak has no metadata, so building a dangling `Weak` panics
    #[test]
    #[should_panic(expected = "dangling weak of an unsized type")]
    fn test_unsized_weak_read_empty_panics() {
        let w: RcuWeak<dyn Id> = RcuWeak::new();
        let _ = w.read();
    }

    #[test]
    #[should_panic(expected = "dangling weak of an unsized type")]
    fn test_unsized_weak_take_empty_panics() {
        let w: RcuWeak<dyn Id> = RcuWeak::new();
        let _ = w.take();
    }

    #[test]
    #[should_panic(expected = "dangling weak of an unsized type")]
    fn test_unsized_weak_into_weak_empty_panics() {
        let w: RcuWeak<dyn Id> = RcuWeak::new();
        let _ = w.into_weak();
    }

    #[test]
    #[should_panic(expected = "dangling weak of an unsized type")]
    fn test_unsized_weak_write_dangling_empty_panics() {
        let w: RcuWeak<dyn Id> = RcuWeak::new();
        let dangling: alloc::sync::Weak<dyn Id> = alloc::sync::Weak::<Small>::new();
        let _ = w.write(dangling);
    }

    #[test]
    #[should_panic(expected = "dangling weak of an unsized type")]
    fn test_unsized_weak_compare_exchange_empty_panics() {
        use Ordering::SeqCst;
        let w: RcuWeak<dyn Id> = RcuWeak::new();
        let dangling: alloc::sync::Weak<dyn Id> = alloc::sync::Weak::<Small>::new();
        // the exchange succeeds and must return the old (dangling) weak, but the
        // cell has no metadata to build it with
        let _ = w.compare_exchange(&dangling, dangling.clone(), SeqCst, SeqCst);
    }

    // writing a live weak to an empty unsized cell fixes the metadata first, so
    // returning the old (empty) value as a dangling weak works
    #[test]
    fn test_unsized_weak_write_on_empty() {
        let a = Arc::new(Small(3)) as Arc<dyn Id>;
        let w: RcuWeak<dyn Id> = RcuWeak::new();
        let old = w.write(Arc::downgrade(&a));
        assert!(old.upgrade().is_none());
        assert_eq!(w.upgrade().unwrap().id(), 3);
        assert!(w.take().upgrade().is_some());
        assert!(w.upgrade().is_none());
    }

    #[test]
    fn test_weak_drop_releases_refs() {
        let a = Arc::new(1u32);
        let b = Arc::new(2u32);
        let w: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&a));
        assert_eq!(Arc::weak_count(&a), 1);

        // replacing the value releases the old weak
        let old = w.write(Arc::downgrade(&b));
        assert!(old.upgrade().is_some());
        assert_eq!(Arc::weak_count(&a), 1); // `old`
        assert_eq!(Arc::weak_count(&b), 1); // the cell
        drop(old);
        assert_eq!(Arc::weak_count(&a), 0);

        // dropping the cell releases the weak it owns
        drop(w);
        assert_eq!(Arc::weak_count(&b), 0);
    }

    #[test]
    fn test_weak_concurrent() {
        const N: usize = size::WEAK_OPS;
        let a = Arc::new(1u32);
        let b = Arc::new(2u32);
        let w: Arc<RcuWeak<u32>> = Arc::new(RcuWeak::from(Arc::downgrade(&a)));

        let readers: std::vec::Vec<_> = (0..3)
            .map(|_| {
                let w = w.clone();
                std::thread::spawn(move || {
                    for _ in 0..size::READER_READS {
                        let cur = w.read();
                        // the writers only store weaks to live `Arc`s, so every
                        // weak in the cell upgrades
                        assert!(cur.upgrade().is_some());
                        assert!(w.upgrade().is_some());
                    }
                })
            })
            .collect();

        let writers: std::vec::Vec<_> = (0..2)
            .map(|i| {
                let w = w.clone();
                let a = a.clone();
                let b = b.clone();
                std::thread::spawn(move || {
                    for j in 0..N {
                        if (i + j) % 2 == 0 {
                            drop(w.write(Arc::downgrade(&a)));
                        } else {
                            let old = w
                                .update(|_| Some(Arc::downgrade(&b)))
                                .expect("the cell is never empty");
                            drop(old);
                        }
                    }
                })
            })
            .collect();

        for t in writers {
            t.join().unwrap();
        }
        for t in readers {
            t.join().unwrap();
        }

        assert!(w.upgrade().is_some());
        drop(w);
        // every weak the cell owned was released
        assert_eq!(Arc::weak_count(&a), 0);
        assert_eq!(Arc::weak_count(&b), 0);
    }

    #[test]
    fn test_concurrent_update_and_write() {
        static LIVE: AtomicUsize = AtomicUsize::new(0);
        struct Foo(u64);
        impl Foo {
            fn new(v: u64) -> Self {
                LIVE.fetch_add(1, Ordering::Relaxed);
                Foo(v)
            }
        }
        impl Drop for Foo {
            fn drop(&mut self) {
                LIVE.fetch_sub(1, Ordering::Relaxed);
            }
        }

        const N: u64 = size::CELL_OPS;
        let c: Arc<RcuCell<Foo>> = Arc::new(RcuCell::new(Foo::new(0)));

        let readers: std::vec::Vec<_> = (0..3)
            .map(|_| {
                let c = c.clone();
                std::thread::spawn(move || {
                    for _ in 0..size::READER_READS {
                        let _ = c.read();
                    }
                })
            })
            .collect();

        let updater = {
            let c = c.clone();
            std::thread::spawn(move || {
                for _ in 0..N {
                    c.update(|v| Some(Foo::new(v.map_or(1, |v| v.0 + 1))));
                }
            })
        };
        let writer = {
            let c = c.clone();
            std::thread::spawn(move || {
                for i in 0..N {
                    c.write(Foo::new(i));
                }
            })
        };

        updater.join().unwrap();
        writer.join().unwrap();
        for t in readers {
            t.join().unwrap();
        }

        // every value that was created has been dropped exactly once, except the
        // one the cell still owns
        assert_eq!(LIVE.load(Ordering::Relaxed), 1);
        drop(c);
        assert_eq!(LIVE.load(Ordering::Relaxed), 0);
    }
}
