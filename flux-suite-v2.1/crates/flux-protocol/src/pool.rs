use crossbeam_channel::{bounded, Receiver, Sender};

/// Pre-allocated fixed-capacity buffer pool to prevent per-frame heap allocation spikes
/// on the GPU encode hot path.
pub struct SlabPool {
    tx: Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
    slab_capacity: usize,
}

impl SlabPool {
    pub fn new(count: usize, slab_capacity: usize) -> Self {
        let (tx, rx) = bounded(count);
        for _ in 0..count {
            let _ = tx.try_send(Vec::with_capacity(slab_capacity));
        }
        Self {
            tx,
            rx,
            slab_capacity,
        }
    }

    /// Borrows a pre-allocated buffer (falls back cleanly only if pool is momentarily exhausted).
    pub fn acquire(&self) -> Vec<u8> {
        match self.rx.try_recv() {
            Ok(mut buf) => {
                buf.clear();
                buf
            }
            Err(_) => Vec::with_capacity(self.slab_capacity),
        }
    }

    /// Returns a buffer to the pool without freeing its heap backing.
    pub fn release(&self, mut buf: Vec<u8>) {
        if buf.capacity() <= self.slab_capacity * 2 {
            buf.clear();
            let _ = self.tx.try_send(buf);
        }
    }
}
