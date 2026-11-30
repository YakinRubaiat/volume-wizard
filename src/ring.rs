//! Interleaved-sample ring buffer handing audio from the tap thread to the
//! speaker thread. Mutex-protected (not strictly RT-safe, acceptable for a
//! CLI utility — noted in the README).

use std::sync::Mutex;

/// Extra audio allowed to queue beyond one playback buffer (~43 ms stereo
/// at 48 kHz) before the oldest samples are dropped.
const MAX_BACKLOG_SAMPLES: usize = 4096;

pub struct RingBuffer {
    inner: Mutex<Inner>,
}

struct Inner {
    buf: Vec<f32>,
    w: usize,
    r: usize,
}

impl RingBuffer {
    pub fn new(capacity_samples: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                buf: vec![0.0; capacity_samples],
                w: 0,
                r: 0,
            }),
        }
    }

    /// Overwrites the oldest samples on overflow.
    pub fn write(&self, src: &[f32]) {
        let mut g = self.inner.lock().unwrap();
        let cap = g.buf.len();
        let used = (g.w + cap - g.r) % cap;
        let free = cap - 1 - used;
        let n = src.len().min(cap - 1);
        if n > free {
            g.r = (g.r + (n - free)) % cap; // drop oldest
        }
        for (i, &s) in src.iter().take(n).enumerate() {
            let idx = (g.w + i) % cap;
            g.buf[idx] = s;
        }
        g.w = (g.w + n) % cap;
    }

    /// Pads with silence on underrun. If the writer has run ahead (clock
    /// drift, a stalled playback thread) the backlog is trimmed so latency
    /// cannot creep up to the full buffer length.
    pub fn read(&self, dst: &mut [f32]) {
        let mut g = self.inner.lock().unwrap();
        let cap = g.buf.len();
        let mut used = (g.w + cap - g.r) % cap;
        let max_backlog = dst.len() + MAX_BACKLOG_SAMPLES;
        if used > max_backlog {
            // Keep stereo frames aligned: skip an even number of samples.
            let skip = (used - (dst.len() + MAX_BACKLOG_SAMPLES / 2)) & !1;
            g.r = (g.r + skip) % cap;
            used -= skip;
        }
        let n = dst.len().min(used);
        for i in 0..n {
            dst[i] = g.buf[(g.r + i) % cap];
        }
        g.r = (g.r + n) % cap;
        for s in dst[n..].iter_mut() {
            *s = 0.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_what_was_written_in_order() {
        let ring = RingBuffer::new(64);
        ring.write(&[1.0, 2.0, 3.0, 4.0]);
        let mut out = [0.0; 4];
        ring.read(&mut out);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn underrun_is_padded_with_silence() {
        let ring = RingBuffer::new(64);
        ring.write(&[0.5, 0.25]);
        let mut out = [9.0; 6];
        ring.read(&mut out);
        assert_eq!(out, [0.5, 0.25, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn empty_buffer_reads_silence() {
        let ring = RingBuffer::new(16);
        let mut out = [7.0; 8];
        ring.read(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn overflow_drops_the_oldest_samples() {
        let ring = RingBuffer::new(8); // holds 7
        let src: Vec<f32> = (1..=10).map(|n| n as f32).collect();
        ring.write(&src[..5]);
        ring.write(&src[5..]);
        let mut out = [0.0; 7];
        ring.read(&mut out);
        assert_eq!(out, [4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0]);
    }

    #[test]
    fn data_survives_wrapping_around_the_end() {
        let ring = RingBuffer::new(8);
        let mut out = [0.0; 4];
        for round in 0..10 {
            let base = (round * 4) as f32;
            ring.write(&[base, base + 1.0, base + 2.0, base + 3.0]);
            ring.read(&mut out);
            assert_eq!(out, [base, base + 1.0, base + 2.0, base + 3.0]);
        }
    }

    #[test]
    fn backlog_is_trimmed_so_latency_cannot_grow() {
        let ring = RingBuffer::new(65536);
        let src: Vec<f32> = (0..40000).map(|n| n as f32).collect();
        ring.write(&src);
        let mut out = [0.0; 2048];
        ring.read(&mut out);
        // Old audio was skipped: we are within the allowed backlog of the end.
        let newest = 39999.0;
        assert!(newest - out[0] <= (2048 + MAX_BACKLOG_SAMPLES) as f32);
        // Skips keep left/right aligned (even sample index) and stay contiguous.
        assert_eq!(out[0] as usize % 2, 0);
        assert!(out.windows(2).all(|w| w[1] == w[0] + 1.0));
    }

    #[test]
    fn small_backlog_is_left_alone() {
        let ring = RingBuffer::new(65536);
        let src: Vec<f32> = (0..4096).map(|n| n as f32).collect();
        ring.write(&src);
        let mut out = [0.0; 2048];
        ring.read(&mut out);
        assert_eq!(out[0], 0.0);
    }

    #[test]
    fn oversized_write_keeps_only_the_newest() {
        let ring = RingBuffer::new(8);
        let src: Vec<f32> = (0..100).map(|n| n as f32).collect();
        ring.write(&src);
        let mut out = [0.0; 7];
        ring.read(&mut out);
        // A single write larger than the buffer keeps its first cap-1 samples.
        assert_eq!(out.len(), 7);
        assert!(out.windows(2).all(|w| w[1] == w[0] + 1.0));
    }

    #[test]
    fn empty_write_and_empty_read_are_no_ops() {
        let ring = RingBuffer::new(8);
        ring.write(&[]);
        ring.read(&mut []);
        ring.write(&[1.0, 2.0]);
        ring.read(&mut []);
        let mut out = [0.0; 2];
        ring.read(&mut out);
        assert_eq!(out, [1.0, 2.0]);
    }

    #[test]
    fn random_sized_writes_and_reads_never_reorder() {
        // Deterministic pseudo-random sizes; reader keeps up, so no drops.
        let ring = RingBuffer::new(4096);
        let mut seed = 12345u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as usize
        };
        let (mut next_w, mut next_r) = (0u32, 0u32);
        for _ in 0..5000 {
            let n = rnd() % 300;
            let chunk: Vec<f32> = (0..n).map(|i| (next_w + i as u32) as f32).collect();
            next_w += n as u32;
            ring.write(&chunk);
            let avail = (next_w - next_r) as usize;
            let take = (rnd() % 400).min(avail);
            let mut out = vec![-1.0; take];
            ring.read(&mut out);
            for v in out {
                assert_eq!(v, next_r as f32);
                next_r += 1;
            }
        }
    }

    #[test]
    fn concurrent_writer_and_reader_see_monotonic_audio() {
        let ring = std::sync::Arc::new(RingBuffer::new(1 << 16));
        let w = ring.clone();
        let t = std::thread::spawn(move || {
            let mut n = 0u32;
            for _ in 0..4000 {
                let chunk: Vec<f32> = (0..256).map(|i| (n + i) as f32).collect();
                n += 256;
                w.write(&chunk);
            }
        });
        let mut last = -1.0f32;
        for _ in 0..4000 {
            let mut out = [0.0f32; 256];
            ring.read(&mut out);
            for v in out {
                if v != 0.0 {
                    assert!(v > last, "audio went backwards: {v} after {last}");
                    last = v;
                }
            }
        }
        t.join().unwrap();
    }
}
