//! What captures and encoders hold on the graphics card, counted for the memory report. The driver keeps its own
//! bookkeeping for each of them in the process, which no one can count.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Things held, and the bytes they take.
pub(crate) struct Counter {
    items: AtomicUsize,
    bytes: AtomicUsize,
}

/// The pictures between a captured window and its encoder: the frame pool, the converted pictures, the encoder's copies.
pub(crate) static TEXTURES: Counter = Counter::new();
/// Open hardware encoders, without bytes.
pub(crate) static ENCODERS: Counter = Counter::new();

impl Counter {
    const fn new() -> Self {
        Self { items: AtomicUsize::new(0), bytes: AtomicUsize::new(0) }
    }

    fn now(&self) -> (usize, usize) {
        (self.items.load(Ordering::Relaxed), self.bytes.load(Ordering::Relaxed))
    }
}

/// How many textures captures hold, and their bytes.
pub fn textures() -> (usize, usize) {
    TEXTURES.now()
}

/// How many hardware encoders are open.
pub fn encoders() -> usize {
    ENCODERS.now().0
}

/// Counts its items for as long as it lives.
#[cfg(any(windows, test))]
pub(crate) struct Held {
    counter: &'static Counter,
    items: usize,
    bytes: usize,
}

#[cfg(any(windows, test))]
impl Held {
    pub(crate) fn new(counter: &'static Counter, items: usize, bytes: usize) -> Self {
        counter.items.fetch_add(items, Ordering::Relaxed);
        counter.bytes.fetch_add(bytes, Ordering::Relaxed);
        Self { counter, items, bytes }
    }

    /// One picture in the encoder's format: a byte of brightness a pixel, and half a byte of colour.
    #[cfg(windows)]
    pub(crate) fn nv12(width: u32, height: u32) -> Self {
        Self::new(&TEXTURES, 1, width as usize * height as usize * 3 / 2)
    }
}

#[cfg(any(windows, test))]
impl Drop for Held {
    fn drop(&mut self) {
        self.counter.items.fetch_sub(self.items, Ordering::Relaxed);
        self.counter.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_held_counts_until_it_is_dropped() {
        static COUNTER: Counter = Counter::new();
        let pool = Held::new(&COUNTER, 4, 4_000);
        let slot = Held::new(&COUNTER, 1, 150);
        assert_eq!(COUNTER.now(), (5, 4_150));
        drop(pool);
        assert_eq!(COUNTER.now(), (1, 150));
        drop(slot);
        assert_eq!(COUNTER.now(), (0, 0));
    }
}
