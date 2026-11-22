#![feature(test)]

extern crate test;

use rcu_cell::{RcuCell, RcuWeak};
use test::Bencher;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

// ---------------------------------------------------------------------------
// Single-threaded benchmarks
// ---------------------------------------------------------------------------

#[bench]
fn rcu_read(b: &mut Bencher) {
    let rcu_cell = RcuCell::new(10);
    b.iter(|| {
        let v = rcu_cell.read().unwrap();
        test::black_box(&*v);
    });
}

#[bench]
fn rcu_with(b: &mut Bencher) {
    let rcu_cell = RcuCell::new(10);
    b.iter(|| {
        rcu_cell.with(|v| {
            test::black_box(&**v.unwrap());
        });
    });
}

#[bench]
fn rcu_read_empty(b: &mut Bencher) {
    let rcu_cell = RcuCell::<u32>::none();
    b.iter(|| test::black_box(rcu_cell.read()));
}

#[bench]
fn rcu_with_empty(b: &mut Bencher) {
    let rcu_cell = RcuCell::<u32>::none();
    b.iter(|| {
        rcu_cell.with(|v| test::black_box(v.is_none()));
    });
}

#[bench]
fn rcu_weak_read(b: &mut Bencher) {
    let a = Arc::new(10u32);
    let w: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&a));
    b.iter(|| {
        let v = w.read();
        test::black_box(v.strong_count());
    });
}

#[bench]
fn rcu_weak_with(b: &mut Bencher) {
    let a = Arc::new(10u32);
    let w: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&a));
    b.iter(|| {
        w.with(|v| test::black_box(v.unwrap().strong_count()));
    });
}

#[bench]
fn rcu_weak_upgrade(b: &mut Bencher) {
    let a = Arc::new(10u32);
    let w: RcuWeak<u32> = RcuWeak::from(Arc::downgrade(&a));
    b.iter(|| {
        test::black_box(w.upgrade());
    });
}

#[bench]
fn rcu_weak_upgrade_empty(b: &mut Bencher) {
    let w: RcuWeak<u32> = RcuWeak::new();
    b.iter(|| test::black_box(w.upgrade()));
}

#[bench]
fn rcu_weak_with_empty(b: &mut Bencher) {
    let w: RcuWeak<u32> = RcuWeak::new();
    b.iter(|| {
        w.with(|v| test::black_box(v.is_none()));
    });
}

#[bench]
fn rcu_write(b: &mut Bencher) {
    let rcu_cell = RcuCell::new(0);
    let mut i = 0;
    b.iter(|| {
        i += 1;
        let v = rcu_cell.write(i).unwrap();
        assert_eq!(*v, i - 1);
    });
}

// ---------------------------------------------------------------------------
// Concurrent benchmarks
//
// Spawning the threads inside `b.iter` measures thread creation, not
// contention: with nine threads that is tens of microseconds, far more than the
// work itself. `concurrent` spawns the workers once, before the measurement,
// and runs them in rounds: `b.iter` releases a round at a barrier, the workers
// run `OPS` calls each, and the next round starts when all of them are done.
// Thread startup and teardown are outside the measured rounds, and a round is
// started and stopped by barriers, so the workers run at the same time.
//
// The reported ns/iter is the duration of one round, i.e. `OPS` calls per
// worker, not a single call. The number of writers is part of the name; the
// readers are always `READERS`.
//
// The values are deliberately not reference counted by the benchmark itself: a
// live counter would be a contended atomic on the writer path, and a value can
// be dropped by a different writer than the one that created it. The leak
// checks are in the unit tests, e.g. `test_concurrent_update_and_write`.
// ---------------------------------------------------------------------------

const READERS: usize = 8;
// big enough that the two barrier round trips are negligible against the work
const OPS: usize = 10_000;

/// Runs `writers` writers and `readers` readers concurrently, one round per
/// `b.iter` call.
fn concurrent(
    b: &mut Bencher,
    writers: usize,
    readers: usize,
    writer: impl Fn() + Sync,
    reader: impl Fn() + Sync,
) {
    let workers = writers + readers;
    let start = Barrier::new(workers + 1);
    let done = Barrier::new(workers + 1);
    let stop = AtomicBool::new(false);

    std::thread::scope(|scope| {
        for i in 0..workers {
            let start = &start;
            let done = &done;
            let stop = &stop;
            let writer = &writer;
            let reader = &reader;
            scope.spawn(move || loop {
                start.wait();
                if stop.load(Ordering::Acquire) {
                    done.wait();
                    break;
                }
                if i < writers {
                    for _ in 0..OPS {
                        writer();
                    }
                } else {
                    for _ in 0..OPS {
                        reader();
                    }
                }
                done.wait();
            });
        }

        b.iter(|| {
            start.wait();
            done.wait();
        });

        // release the workers one last time so they observe `stop` and exit
        stop.store(true, Ordering::Release);
        start.wait();
        done.wait();
    });
}

struct Foo(usize);

fn bench_update(b: &mut Bencher, writers: usize) {
    let cell = RcuCell::new(Foo(0));
    concurrent(
        b,
        writers,
        READERS,
        || {
            cell.update(|_| Some(Foo(0)));
        },
        || {
            let v = cell.read().unwrap();
            test::black_box(v.0);
        },
    );
}

fn bench_write(b: &mut Bencher, writers: usize) {
    let cell = RcuCell::new(Foo(0));
    concurrent(
        b,
        writers,
        READERS,
        || {
            cell.write(Foo(0));
        },
        || {
            let v = cell.read().unwrap();
            test::black_box(v.0);
        },
    );
}

fn bench_arc_swap(b: &mut Bencher, writers: usize) {
    use arc_swap::ArcSwap;
    let cell = ArcSwap::new(Arc::new(Foo(0)));
    concurrent(
        b,
        writers,
        READERS,
        || {
            cell.store(Arc::new(Foo(0)));
        },
        // `load` is the weaker, borrowed comparison; `read` clones the `Arc`
        || {
            let v = cell.load();
            test::black_box(v.0);
        },
    );
}

fn bench_rwlock(b: &mut Bencher, writers: usize) {
    use spin::RwLock;
    let cell = RwLock::new(Arc::new(Foo(0)));
    concurrent(
        b,
        writers,
        READERS,
        || {
            *cell.write() = Arc::new(Foo(0));
        },
        || {
            let v: Arc<Foo> = cell.read().clone();
            test::black_box(v.0);
        },
    );
}

#[bench]
fn read_update_1(b: &mut Bencher) {
    bench_update(b, 1)
}

#[bench]
fn read_update_2(b: &mut Bencher) {
    bench_update(b, 2)
}

#[bench]
fn read_update_4(b: &mut Bencher) {
    bench_update(b, 4)
}

#[bench]
fn read_write_1(b: &mut Bencher) {
    bench_write(b, 1)
}

#[bench]
fn read_write_2(b: &mut Bencher) {
    bench_write(b, 2)
}

#[bench]
fn read_write_4(b: &mut Bencher) {
    bench_write(b, 4)
}

#[bench]
fn read_write_8(b: &mut Bencher) {
    bench_write(b, 8)
}

#[bench]
fn arc_swap_1(b: &mut Bencher) {
    bench_arc_swap(b, 1)
}

#[bench]
fn arc_swap_4(b: &mut Bencher) {
    bench_arc_swap(b, 4)
}

#[bench]
fn rwlock_arc_1(b: &mut Bencher) {
    bench_rwlock(b, 1)
}

#[bench]
fn rwlock_arc_4(b: &mut Bencher) {
    bench_rwlock(b, 4)
}

// ---------------------------------------------------------------------------
// Dynamic dispatch
// ---------------------------------------------------------------------------

trait Val: Send + Sync {
    fn get(&self) -> usize;
}

struct Num(usize);

impl Val for Num {
    fn get(&self) -> usize {
        self.0
    }
}

// all values are coerced in this one function so they share a single vtable address,
// which is required when the 128-bit atomic is not available
#[inline(never)]
fn new_val(v: usize) -> Arc<dyn Val> {
    Arc::new(Num(v))
}

#[bench]
fn rcu_dyn_read(b: &mut Bencher) {
    let a = new_val(10);
    let rcu_cell: RcuCell<dyn Val> = RcuCell::from(a);
    b.iter(|| {
        let v = rcu_cell.read().unwrap();
        test::black_box(v.get());
    });
}

#[bench]
fn rcu_dyn_with(b: &mut Bencher) {
    let a = new_val(10);
    let rcu_cell: RcuCell<dyn Val> = RcuCell::from(a);
    b.iter(|| {
        rcu_cell.with(|v| {
            test::black_box(v.unwrap().get());
        });
    });
}

#[bench]
fn rcu_dyn_write(b: &mut Bencher) {
    let a = new_val(0);
    let rcu_cell: RcuCell<dyn Val> = RcuCell::from(a);
    let mut i = 0;
    b.iter(|| {
        i += 1;
        let v = rcu_cell.write(new_val(i)).unwrap();
        assert_eq!(v.get(), i - 1);
    });
}

#[bench]
fn rcu_dyn_compare_exchange(b: &mut Bencher) {
    let cell: RcuCell<dyn Val> = RcuCell::from(new_val(1));
    // the value that is not in the cell, exchanged back and forth so the loop
    // does not allocate; a `Cell` hands it across the `FnMut` closure
    let held = std::cell::Cell::new(Some(new_val(2)));
    b.iter(|| {
        // the caller's `current` must be a handle to the stored value
        let cur = cell.with(|v| v.cloned()).unwrap();
        let next = held.take().unwrap();
        let old = cell
            .compare_exchange(Some(&cur), Some(next), Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .unwrap()
            .unwrap();
        held.set(Some(old));
    });
}

fn bench_dyn_write(b: &mut Bencher, writers: usize) {
    let cell: RcuCell<dyn Val> = RcuCell::from(new_val(0));
    concurrent(
        b,
        writers,
        READERS,
        || {
            cell.write(new_val(0));
        },
        || {
            let v = cell.read().unwrap();
            test::black_box(v.get());
        },
    );
}

#[bench]
fn read_write_dyn_1(b: &mut Bencher) {
    bench_dyn_write(b, 1)
}

#[bench]
fn read_write_dyn_4(b: &mut Bencher) {
    bench_dyn_write(b, 4)
}
