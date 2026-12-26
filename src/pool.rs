use crossbeam_queue::ArrayQueue;
use std::cell::UnsafeCell;
use std::fmt::{Debug, Formatter};
use std::mem::{self, ManuallyDrop};
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::DynamicReset;

// Packed layout of `PoolInner::state`:
//   [ MSB: OPEN_BIT | middle bits: active `items` accessors | low bits: total refs ]
//
// - `OPEN_BIT` is set while at least one `DynamicPool` handle is alive.
// - `active` starts at 1 (held by the live `DynamicPool` handles) and is incremented via CAS
//   only while `OPEN_BIT` is set. When the last `DynamicPool` drops, it clears `OPEN_BIT` and
//   subtracts 1 from `active`. Because `active` can never be incremented once `OPEN_BIT` is
//   cleared, `active` transitions to 0 with `OPEN_BIT == 0` exactly once; that unique thread
//   drops `items` (`ArrayQueue<T>` and all idle elements) immediately and releases the `+1`
//   reference owned by `items`.
// - `refs` starts at 2 (1 for the initial `DynamicPool` handle + 1 owned by `items` until
//   `items` is dropped) and counts every live `DynamicPool` and `DynamicPoolItem` handle.
//   When `refs` reaches 0, `PoolInner` itself is deallocated.
const USIZE_BITS: usize = mem::size_of::<usize>() * 8;
const OPEN_BIT: usize = 1usize << (USIZE_BITS - 1);

#[cfg(target_pointer_width = "64")]
const ACTIVE_SHIFT: usize = 40;
#[cfg(not(target_pointer_width = "64"))]
const ACTIVE_SHIFT: usize = 20;

const ACTIVE_ONE: usize = 1usize << ACTIVE_SHIFT;
const REF_ONE: usize = 1usize;
const REF_MASK: usize = ACTIVE_ONE - 1;
const ACTIVE_MASK: usize = (!OPEN_BIT) & (!REF_MASK);
const MAX_REFS: usize = REF_MASK >> 1;
const MAX_ACTIVE: usize = (ACTIVE_MASK >> ACTIVE_SHIFT) >> 1;

struct PoolInner<T> {
    state: AtomicUsize,
    pool_handles: AtomicUsize,
    items: UnsafeCell<ManuallyDrop<ArrayQueue<T>>>,
    create: UnsafeCell<ManuallyDrop<Box<dyn Fn() -> T + Sync + Send + 'static>>>,
}

struct RefGuard<T>(NonNull<PoolInner<T>>);

impl<T> Drop for RefGuard<T> {
    #[inline]
    fn drop(&mut self) {
        // Safety: each `RefGuard` owns one `REF_ONE` count in `state`.
        let inner = unsafe { self.0.as_ref() };
        if (inner.state.fetch_sub(REF_ONE, Ordering::AcqRel) & REF_MASK) == REF_ONE {
            // Safety: `refs` reached 0 with `AcqRel`, so all `DynamicPool` handles,
            // `DynamicPoolItem` handles, `items`, and `create` have already been dropped.
            drop(unsafe { Box::from_raw(self.0.as_ptr()) });
        }
    }
}

/// a lock-free, thread-safe, dynamically-sized object pool.
///
/// this pool begins with an initial capacity and will continue creating new objects on request when none are available.
/// pooled objects are returned to the pool on destruction (with an extra provision to optionally "reset" the state of
/// an object for re-use).
///
/// if, during an attempted return, a pool already has `maximum_capacity` objects in the pool, the pool will throw away
/// that object.
pub struct DynamicPool<T: DynamicReset> {
    data: NonNull<PoolInner<T>>,
}

// Safety: `ArrayQueue<T>` is `Send + Sync` when `T: Send`, `create` is `Send + Sync`, and
// `PoolInner` synchronizes destruction of `items`, `create`, and itself atomically.
unsafe impl<T: DynamicReset + Send> Send for DynamicPool<T> {}
unsafe impl<T: DynamicReset + Send> Sync for DynamicPool<T> {}

impl<T: DynamicReset + Debug> Debug for DynamicPool<T> {
    fn fmt(&self, formatter: &mut Formatter) -> Result<(), std::fmt::Error> {
        // Safety: `&self` guarantees `pool_handles >= 1`, so `items` is initialized and live.
        let items = unsafe { &*self.data.as_ref().items.get() };
        formatter
            .debug_struct("DynamicPool")
            .field("items", items)
            .field("create", &"Box<dyn Fn() -> T>")
            .finish()
    }
}

impl<T: DynamicReset> DynamicPool<T> {
    /// creates a new `DynamicPool<T>`. this pool will create `initial_capacity` objects, and retain up to
    /// `maximum_capacity` objects.
    ///
    /// # panics.
    ///
    /// panics if `initial_capacity > maximum_capacity`.
    pub fn new<F: Fn() -> T + Sync + Send + 'static>(
        initial_capacity: usize,
        maximum_capacity: usize,
        create: F,
    ) -> DynamicPool<T> {
        assert![initial_capacity <= maximum_capacity];

        let items = ArrayQueue::new(maximum_capacity);

        for x in (0..initial_capacity).map(|_| create()) {
            items
                .push(x)
                .expect("invariant: items.len() always less than initial_capacity.");
        }

        let inner = Box::new(PoolInner {
            state: AtomicUsize::new(OPEN_BIT | ACTIVE_ONE | (2 * REF_ONE)),
            pool_handles: AtomicUsize::new(1),
            items: UnsafeCell::new(ManuallyDrop::new(items)),
            create: UnsafeCell::new(ManuallyDrop::new(Box::new(create))),
        });

        let data = NonNull::from(Box::leak(inner));

        DynamicPool { data }
    }

    /// takes an item from the pool, creating one if none are available.
    #[inline]
    pub fn take(&self) -> DynamicPoolItem<T> {
        // Safety: `&self` guarantees `pool_handles >= 1`, so `items` and `create` are live.
        let inner = unsafe { self.data.as_ref() };
        let items = unsafe { &*inner.items.get() };
        let object = items
            .pop()
            .unwrap_or_else(|_| unsafe { (**inner.create.get())() });

        let prev = inner.state.fetch_add(REF_ONE, Ordering::Relaxed);
        if (prev & REF_MASK) > MAX_REFS {
            std::process::abort();
        }

        DynamicPoolItem {
            data: self.data,
            object: ManuallyDrop::new(object),
        }
    }

    /// attempts to take an item from the pool, returning `none` if none is available. will never allocate.
    #[inline]
    pub fn try_take(&self) -> Option<DynamicPoolItem<T>> {
        // Safety: `&self` guarantees `pool_handles >= 1`, so `items` is live.
        let inner = unsafe { self.data.as_ref() };
        let items = unsafe { &*inner.items.get() };
        let object = items.pop().ok()?;

        let prev = inner.state.fetch_add(REF_ONE, Ordering::Relaxed);
        if (prev & REF_MASK) > MAX_REFS {
            std::process::abort();
        }

        Some(DynamicPoolItem {
            data: self.data,
            object: ManuallyDrop::new(object),
        })
    }

    /// returns the number of free objects in the pool.
    #[inline]
    pub fn available(&self) -> usize {
        // Safety: `&self` guarantees `pool_handles >= 1`, so `items` is live.
        unsafe { (&*self.data.as_ref().items.get()).len() }
    }

    /// returns the number of objects currently in use. does not include objects that have been detached.
    #[inline]
    pub fn used(&self) -> usize {
        // Safety: `&self` guarantees `PoolInner` is live and `items` still holds its `+1` ref.
        let inner = unsafe { self.data.as_ref() };
        let refs = inner.state.load(Ordering::Relaxed) & REF_MASK;
        let handles = inner.pool_handles.load(Ordering::Relaxed);
        refs.saturating_sub(handles + 1)
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        // Safety: `&self` guarantees `pool_handles >= 1`, so `items` is live.
        unsafe { (&*self.data.as_ref().items.get()).capacity() }
    }
}

impl<T: DynamicReset> Clone for DynamicPool<T> {
    #[inline]
    fn clone(&self) -> Self {
        let inner = unsafe { self.data.as_ref() };
        inner.pool_handles.fetch_add(1, Ordering::Relaxed);
        let prev = inner.state.fetch_add(REF_ONE, Ordering::Relaxed);
        if (prev & REF_MASK) > MAX_REFS {
            std::process::abort();
        }
        Self { data: self.data }
    }
}

impl<T: DynamicReset> Drop for DynamicPool<T> {
    fn drop(&mut self) {
        // Keep this handle's `REF_ONE` alive until `items` and `create` cleanup completes.
        let _pool_ref = RefGuard(self.data);
        let inner = unsafe { self.data.as_ref() };
        if inner.pool_handles.fetch_sub(1, Ordering::AcqRel) == 1 {
            struct CreateDropGuard<T>(NonNull<PoolInner<T>>);
            impl<T> Drop for CreateDropGuard<T> {
                fn drop(&mut self) {
                    // Safety: `pool_handles` reached 0 with `AcqRel`, so no `DynamicPool`
                    // remains to call `create`. `_pool_ref` keeps `PoolInner` alive.
                    unsafe { ManuallyDrop::drop(&mut *self.0.as_ref().create.get()) };
                }
            }

            // Declared before dropping `items` so `create` is still dropped if `T::drop` panics,
            // and in normal execution `items` drops before `create` (matching struct field order).
            let _create_guard = CreateDropGuard(self.data);

            let prev = inner
                .state
                .fetch_sub(OPEN_BIT + ACTIVE_ONE, Ordering::AcqRel);
            if (prev & ACTIVE_MASK) == ACTIVE_ONE {
                // Safety: `OPEN_BIT` is now 0 and `active` hit 0 for the unique time; no other
                // thread accesses `items`. `_items_ref` releases `items`'s `+1` ref even on unwind.
                let _items_ref = RefGuard(self.data);
                unsafe { ManuallyDrop::drop(&mut *inner.items.get()) };
            }
        }
    }
}

/// an object, checked out from a dynamic pool object.
pub struct DynamicPoolItem<T: DynamicReset> {
    data: NonNull<PoolInner<T>>,
    object: ManuallyDrop<T>,
}

// Safety: `DynamicPoolItem` owns `T` and a ref-counted handle to `PoolInner<T>`.
unsafe impl<T: DynamicReset + Send> Send for DynamicPoolItem<T> {}
unsafe impl<T: DynamicReset + Send + Sync> Sync for DynamicPoolItem<T> {}

impl<T: DynamicReset + Debug> Debug for DynamicPoolItem<T> {
    fn fmt(&self, formatter: &mut Formatter) -> Result<(), std::fmt::Error> {
        formatter
            .debug_struct("DynamicPoolItem")
            .field("object", &*self.object)
            .finish()
    }
}

impl<T: DynamicReset> DynamicPoolItem<T> {
    /// detaches this instance from the pool, returns T.
    #[inline]
    pub fn detach(self) -> T {
        let mut this = ManuallyDrop::new(self);
        let _ref_guard = RefGuard(this.data);
        // Safety: `this` is wrapped in `ManuallyDrop`, so `DynamicPoolItem::drop` will not run.
        unsafe { ManuallyDrop::take(&mut this.object) }
    }
}

impl<T: DynamicReset> AsRef<T> for DynamicPoolItem<T> {
    #[inline]
    fn as_ref(&self) -> &T {
        &self.object
    }
}

impl<T: DynamicReset> Deref for DynamicPoolItem<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.object
    }
}

impl<T: DynamicReset> DerefMut for DynamicPoolItem<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.object
    }
}

impl<T: DynamicReset> Drop for DynamicPoolItem<T> {
    #[inline]
    fn drop(&mut self) {
        // Ensures our `REF_ONE` is released if `object.reset()` panics or if the pool is closed.
        let ref_guard = RefGuard(self.data);
        // Safety: `Drop::drop` runs at most once and `detach` suppresses it via `ManuallyDrop`.
        let mut object = unsafe { ManuallyDrop::take(&mut self.object) };
        object.reset();

        let inner = unsafe { self.data.as_ref() };
        let mut state = inner.state.load(Ordering::Relaxed);
        loop {
            if state & OPEN_BIT == 0 {
                // Pool is already closed; `object` and `ref_guard` drop on return.
                return;
            }
            if ((state & ACTIVE_MASK) >> ACTIVE_SHIFT) > MAX_ACTIVE {
                std::process::abort();
            }
            match inner.state.compare_exchange_weak(
                state,
                state + ACTIVE_ONE,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => state = next,
            }
        }

        // Hold any overflowed object across the atomic release so a panic in `T::drop`
        // cannot leak `ACTIVE_ONE`.
        let overflow = {
            // Safety: we incremented `active` while `OPEN_BIT` was set, so `items` cannot
            // be dropped until after we subtract `ACTIVE_ONE`.
            let items = unsafe { &*inner.items.get() };
            items.push(object).err()
        };

        // Release both `ACTIVE_ONE` and this item's `REF_ONE` in a single atomic operation.
        mem::forget(ref_guard);
        let prev = inner
            .state
            .fetch_sub(ACTIVE_ONE + REF_ONE, Ordering::AcqRel);
        if (prev & OPEN_BIT) == 0 && (prev & ACTIVE_MASK) == ACTIVE_ONE {
            // Safety: `OPEN_BIT` was cleared while we held `ACTIVE_ONE`, and we were the
            // unique last active accessor; `items`'s own `+1` ref keeps `PoolInner` alive
            // until `_items_ref` drops.
            let _items_ref = RefGuard(self.data);
            unsafe { ManuallyDrop::drop(&mut *inner.items.get()) };
        }
        drop(overflow);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::panic::{self, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;
    use std::thread;

    #[derive(Debug)]
    struct Tracked {
        val: u64,
        resets: Arc<AtomicUsize>,
        drops: Arc<AtomicUsize>,
    }

    impl DynamicReset for Tracked {
        fn reset(&mut self) {
            self.val = 0;
            self.resets.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn basic_lifecycle_and_counts() {
        let resets = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let r = resets.clone();
        let d = drops.clone();

        let pool = DynamicPool::new(2, 4, move || Tracked {
            val: 0,
            resets: r.clone(),
            drops: d.clone(),
        });

        assert_eq!(pool.capacity(), 4);
        assert_eq!(pool.available(), 2);
        assert_eq!(pool.used(), 0);

        let mut a = pool.take();
        let b = pool.try_take().unwrap();
        assert!(pool.try_take().is_none());
        assert_eq!(pool.available(), 0);
        assert_eq!(pool.used(), 2);

        a.val = 42;
        assert_eq!(a.as_ref().val, 42);

        let pool2 = pool.clone();
        assert_eq!(pool2.used(), 2);

        drop(a);
        assert_eq!(pool.available(), 1);
        assert_eq!(pool.used(), 1);
        assert_eq!(resets.load(Ordering::Relaxed), 1);

        let a2 = pool.try_take().unwrap();
        assert_eq!(a2.val, 0);
        let detached = a2.detach();
        assert_eq!(pool.used(), 1);
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        drop(detached);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(resets.load(Ordering::Relaxed), 1);

        drop(b);
        assert_eq!(pool.available(), 1);
        assert_eq!(pool.used(), 0);

        drop(pool2);
        assert_eq!(pool.available(), 1);
        drop(pool);
        assert_eq!(drops.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn dropping_pool_frees_idle_items_and_create_resources_immediately() {
        let resets = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let create_dropped = Arc::new(AtomicBool::new(false));
        let r = resets.clone();
        let d = drops.clone();
        let flag = DropFlag(create_dropped.clone());

        let pool = DynamicPool::new(3, 4, move || {
            let _keep = &flag;
            Tracked {
                val: 0,
                resets: r.clone(),
                drops: d.clone(),
            }
        });
        let held = pool.take();
        assert_eq!(pool.available(), 2);
        assert!(!create_dropped.load(Ordering::SeqCst));

        // Debug formatting while pool is alive.
        assert!(format!("{:?}", pool).contains("DynamicPool"));

        drop(pool);
        // Both idle items and resources captured by `create` must be dropped immediately
        // when the last pool handle drops, even while a checked-out item is still alive.
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        assert!(create_dropped.load(Ordering::SeqCst));

        // Debug formatting a live item after pool destruction must remain sound.
        assert!(format!("{:?}", held).contains("DynamicPoolItem"));

        drop(held);
        assert_eq!(resets.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn send_sync_and_multithreaded() {
        struct SendNotSync(Cell<u64>);
        impl DynamicReset for SendNotSync {
            fn reset(&mut self) {
                self.0.set(0);
            }
        }

        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DynamicPool<Tracked>>();
        assert_send_sync::<DynamicPoolItem<Tracked>>();
        assert_send_sync::<DynamicPool<SendNotSync>>();
        assert_send::<DynamicPoolItem<SendNotSync>>();

        let resets = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let r = resets.clone();
        let d = drops.clone();

        let pool = DynamicPool::new(8, 16, move || Tracked {
            val: 0,
            resets: r.clone(),
            drops: d.clone(),
        });

        let mut handles = Vec::new();
        for tid in 0..4u64 {
            let p = pool.clone();
            handles.push(thread::spawn(move || {
                for i in 0..10_000u64 {
                    let mut item = p.take();
                    item.val = tid ^ i;
                    assert_eq!(item.val, tid ^ i);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(pool.used(), 0);
        assert!(pool.available() <= 16);
        assert_eq!(resets.load(Ordering::Relaxed), 40_000);
        drop(pool);
    }

    #[test]
    fn concurrent_pool_drop_races_with_item_drops() {
        let total_created = Arc::new(AtomicUsize::new(0));
        let total_dropped = Arc::new(AtomicUsize::new(0));
        let creates_dropped = Arc::new(AtomicUsize::new(0));

        for _ in 0..500 {
            let tc = total_created.clone();
            let td = total_dropped.clone();
            let cd = creates_dropped.clone();
            struct CountDrop(Arc<AtomicUsize>);
            impl Drop for CountDrop {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            let guard = CountDrop(cd);
            let resets = Arc::new(AtomicUsize::new(0));
            let r = resets.clone();

            let pool = DynamicPool::new(2, 4, move || {
                let _keep = &guard;
                tc.fetch_add(1, Ordering::SeqCst);
                Tracked {
                    val: 0,
                    resets: r.clone(),
                    drops: td.clone(),
                }
            });

            let items: Vec<_> = (0..6).map(|_| pool.take()).collect();
            let mut threads = Vec::new();
            for item in items {
                threads.push(thread::spawn(move || {
                    drop(item);
                }));
            }
            drop(pool);
            for t in threads {
                t.join().unwrap();
            }
        }

        assert_eq!(creates_dropped.load(Ordering::SeqCst), 500);
        assert_eq!(
            total_created.load(Ordering::SeqCst),
            total_dropped.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn panic_in_reset_or_drop_still_cleans_up() {
        struct PanicReset {
            drops: Arc<AtomicUsize>,
        }
        impl DynamicReset for PanicReset {
            fn reset(&mut self) {
                panic!("reset boom");
            }
        }
        impl Drop for PanicReset {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let create_dropped = Arc::new(AtomicBool::new(false));
        let d = drops.clone();
        let flag = DropFlag(create_dropped.clone());
        let pool = DynamicPool::new(1, 2, move || {
            let _keep = &flag;
            PanicReset { drops: d.clone() }
        });
        let item = pool.take();
        let res = panic::catch_unwind(AssertUnwindSafe(move || {
            drop(item);
        }));
        assert!(res.is_err());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(pool.used(), 0);
        drop(pool);
        assert!(create_dropped.load(Ordering::SeqCst));
    }
}
