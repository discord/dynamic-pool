use crossbeam_queue::ArrayQueue;
use std::fmt::{Debug, Formatter};
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::DynamicReset;

/// a lock-free, thread-safe, dynamically-sized object pool.
///
/// this pool begins with an initial capacity and will continue creating new objects on request when none are available.
/// pooled objects are returned to the pool on destruction (with an extra provision to optionally "reset" the state of
/// an object for re-use).
///
/// if, during an attempted return, a pool already has `maximum_capacity` objects in the pool, the pool will throw away
/// that object.
#[derive(Debug)]
pub struct DynamicPool<T: DynamicReset> {
    data: Arc<PoolData<T>>,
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

        let data = PoolData {
            items,
            create: Box::new(create),
            pool_handles: AtomicUsize::new(1),
        };
        let data = Arc::new(data);

        DynamicPool { data }
    }

    /// takes an item from the pool, creating one if none are available.
    #[inline]
    pub fn take(&self) -> DynamicPoolItem<T> {
        let object = self
            .data
            .items
            .pop()
            .unwrap_or_else(|_| (self.data.create)());

        DynamicPoolItem {
            data: ManuallyDrop::new(Arc::clone(&self.data)),
            object: ManuallyDrop::new(object),
        }
    }

    /// attempts to take an item from the pool, returning `none` if none is available. will never allocate.
    #[inline]
    pub fn try_take(&self) -> Option<DynamicPoolItem<T>> {
        let object = self.data.items.pop().ok()?;
        let data = ManuallyDrop::new(Arc::clone(&self.data));

        Some(DynamicPoolItem {
            data,
            object: ManuallyDrop::new(object),
        })
    }

    /// returns the number of free objects in the pool.
    #[inline]
    pub fn available(&self) -> usize {
        self.data.items.len()
    }

    /// returns the number of objects currently in use. does not include objects that have been detached.
    #[inline]
    pub fn used(&self) -> usize {
        Arc::strong_count(&self.data).saturating_sub(self.data.pool_handles.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.data.items.capacity()
    }
}

impl<T: DynamicReset> Clone for DynamicPool<T> {
    fn clone(&self) -> Self {
        let data = self.data.clone();
        data.pool_handles.fetch_add(1, Ordering::Relaxed);
        Self { data }
    }
}

impl<T: DynamicReset> Drop for DynamicPool<T> {
    fn drop(&mut self) {
        if self.data.pool_handles.fetch_sub(1, Ordering::SeqCst) == 1 {
            while self.data.items.pop().is_ok() {}
        }
    }
}

// data shared by a `DynamicPool`.
struct PoolData<T> {
    items: ArrayQueue<T>,
    create: Box<dyn Fn() -> T + Sync + Send + 'static>,
    pool_handles: AtomicUsize,
}

impl<T: DynamicReset + Debug> Debug for PoolData<T> {
    fn fmt(&self, formatter: &mut Formatter) -> Result<(), std::fmt::Error> {
        formatter
            .debug_struct("PoolData")
            .field("items", &self.items)
            .field("create", &"Box<dyn Fn() -> T>")
            .finish()
    }
}

/// an object, checked out from a dynamic pool object.
#[derive(Debug)]
pub struct DynamicPoolItem<T: DynamicReset> {
    data: ManuallyDrop<Arc<PoolData<T>>>,
    object: ManuallyDrop<T>,
}

impl<T: DynamicReset> DynamicPoolItem<T> {
    /// detaches this instance from the pool, returns T.
    #[inline]
    pub fn detach(self) -> T {
        let mut this = ManuallyDrop::new(self);
        // Safety: `this` is wrapped in `ManuallyDrop`, so `DynamicPoolItem::drop`
        // will not run; each field is moved/dropped exactly once.
        let object = unsafe { ManuallyDrop::take(&mut this.object) };
        unsafe { ManuallyDrop::drop(&mut this.data) };
        object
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
        // Safety: `Drop::drop` runs at most once and `detach` suppresses it via `ManuallyDrop`.
        let mut object = unsafe { ManuallyDrop::take(&mut self.object) };
        let data = unsafe { ManuallyDrop::take(&mut self.data) };
        object.reset();
        if data.pool_handles.load(Ordering::Acquire) != 0 {
            if data.items.push(object).is_ok()
                && data.pool_handles.load(Ordering::Acquire) == 0
            {
                while data.items.pop().is_ok() {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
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
    fn dropping_pool_frees_idle_items_immediately() {
        let resets = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let r = resets.clone();
        let d = drops.clone();

        let pool = DynamicPool::new(3, 4, move || Tracked {
            val: 0,
            resets: r.clone(),
            drops: d.clone(),
        });
        let held = pool.take();
        assert_eq!(pool.available(), 2);
        drop(pool);
        // The 2 idle items must be dropped immediately when the last pool handle drops.
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        drop(held);
        assert_eq!(resets.load(Ordering::Relaxed), 1);
        assert_eq!(drops.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn send_sync_and_multithreaded() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DynamicPool<Tracked>>();
        assert_send_sync::<DynamicPoolItem<Tracked>>();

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
}
