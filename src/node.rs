//! AppVolumeNode: per-app volume via the macOS Process Tap API — no HAL
//! AudioUnit anywhere.
//!
//! app audio → muted process tap (CATapMuted: the app's own
//!             output is silenced; its audio flows only into the tap)
//!           → private aggregate device
//!           → AudioDeviceCreateIOProcID callback → × gain → ring buffer
//!           → AudioQueue playback → speakers

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::ffi::*;
use crate::ring::RingBuffer;

const RING_CAPACITY_SAMPLES: usize = 65536; // ~0.7 s stereo
const AQ_BUFFER_COUNT: usize = 3;
const AQ_BUFFER_FRAMES: u32 = 512; // ~11 ms @48 kHz per buffer

static NEXT_DEVICE_SERIAL: AtomicU32 = AtomicU32::new(1);

pub struct AppVolumeNode {
    pub pid: i32,
    pub app_name: String,
    object_ids: Vec<AudioObjectID>,

    gain_bits: AtomicU32,
    /// Loudest input sample seen since start (f32 bits). Stays 0.0 when macOS
    /// is feeding the tap silence — the telltale of a missing permission.
    peak_bits: AtomicU32,
    /// Number of capture callbacks delivered by the tap device.
    callbacks: AtomicU32,
    started_at: Option<std::time::Instant>,
    replaces_starved: bool,
    /// Gain the previous playback buffer ended on (playback thread only).
    played_gain: f32,
    ring: RingBuffer,

    tap_id: AudioObjectID,
    aggregate_id: AudioObjectID,
    io_proc_id: AudioDeviceIOProcID,
    output_queue: AudioQueueRef,
    aq_buffers: Vec<AudioQueueBufferRef>,

    mix_scratch: Vec<f32>, // interleaved scratch for the io proc
}

// Device/AudioQueue callbacks pass the node as a raw pointer; all shared
// state inside is atomic or mutex-guarded.
unsafe impl Send for AppVolumeNode {}
unsafe impl Sync for AppVolumeNode {}

impl AppVolumeNode {
    /// Boxed on purpose: the CoreAudio callbacks hold a raw pointer to the
    /// node, so its address must never change once `start` has run.
    pub fn new(app: &crate::procs::AudioApp) -> Box<Self> {
        Box::new(Self {
            pid: app.pid,
            app_name: app.name.clone(),
            object_ids: app.object_ids.clone(),
            gain_bits: AtomicU32::new(1.0f32.to_bits()),
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            callbacks: AtomicU32::new(0),
            started_at: None,
            replaces_starved: false,
            played_gain: 1.0,
            ring: RingBuffer::new(RING_CAPACITY_SAMPLES),
            tap_id: 0,
            aggregate_id: 0,
            io_proc_id: std::ptr::null_mut(),
            output_queue: std::ptr::null_mut(),
            aq_buffers: Vec::new(),
            mix_scratch: Vec::with_capacity(16384),
        })
    }

    /// Process objects this node's tap covers.
    pub fn object_ids(&self) -> &[AudioObjectID] {
        &self.object_ids
    }

    /// 0.0–2.0 (100% = 1.0; up to 200% amplification is allowed).
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        self.gain_bits.store(v.to_bits(), Ordering::Relaxed);
    }

    /// Sets the volume with no fade-in — for a node that has not started yet.
    pub fn set_initial_volume(&mut self, v: f32) {
        self.set_volume(v);
        self.played_gain = v;
    }

    fn is_silent(&self) -> bool {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed)) == 0.0
    }

    fn age(&self) -> std::time::Duration {
        self.started_at.map(|t| t.elapsed()).unwrap_or_default()
    }

    /// True once the tap has been running for `after` without a single
    /// non-silent sample arriving (or replaces a tap that already had).
    pub fn is_starved(&self, after: std::time::Duration) -> bool {
        self.started_at.is_some()
            && self.is_silent()
            && (self.replaces_starved || self.age() >= after)
    }

    /// Whether it is time to try a fresh tap for a silent one.
    pub fn wants_retry(&self, every: std::time::Duration) -> bool {
        self.started_at.is_some() && self.is_silent() && self.age() >= every
    }

    /// Marks this node as the retry of a tap that only ever heard silence.
    pub fn set_replaces_starved(&mut self) {
        self.replaces_starved = true;
    }

    /// (capture callbacks so far, loudest input sample so far)
    pub fn stats(&self) -> (u32, f32) {
        (
            self.callbacks.load(Ordering::Relaxed),
            f32::from_bits(self.peak_bits.load(Ordering::Relaxed)),
        )
    }

    pub fn start(&mut self) -> Result<(), String> {
        let result = unsafe { self.start_inner() };
        self.started_at = Some(std::time::Instant::now());
        if result.is_err() {
            // Never leave a half-built (muting!) tap behind.
            self.stop();
        }
        result
    }

    unsafe fn start_inner(&mut self) -> Result<(), String> {
        // 1. Muted process tap over all of the app's audio processes.
        let tap_desc = make_tap_description(
            &self.object_ids,
            &format!("VolumeWizard [{}]", self.app_name),
        );
        if tap_desc.is_null() {
            return Err("CATapDescription creation returned nil".into());
        }
        let mut tap: AudioObjectID = 0;
        check(
            AudioHardwareCreateProcessTap(tap_desc, &mut tap),
            "AudioHardwareCreateProcessTap",
        )?;
        self.tap_id = tap;

        // 2. Private aggregate device embedding the tap.
        let tap_uid = tap_uid(tap).map_err(|e| oss("get tap UID", e))?;
        let tap_entry = ns_mutable_dict();
        dict_set(tap_entry, "uid", ns_string(&tap_uid));
        dict_set(tap_entry, "drift", ns_number_bool(true));

        let agg_desc = ns_mutable_dict();
        dict_set(agg_desc, "name", ns_string(&format!("VolumeWizard – {}", self.app_name)));
        dict_set(
            agg_desc,
            "uid",
            ns_string(&format!(
                "volumewizard.{}.{}.{}",
                self.pid,
                std::process::id(),
                NEXT_DEVICE_SERIAL.fetch_add(1, Ordering::Relaxed)
            )),
        );
        dict_set(agg_desc, "tapautostart", ns_number_bool(false));
        dict_set(agg_desc, "private", ns_number_bool(true));
        dict_set(agg_desc, "taps", ns_array1(tap_entry));

        let mut agg: AudioObjectID = 0;
        check(
            AudioHardwareCreateAggregateDevice(agg_desc, &mut agg),
            "AudioHardwareCreateAggregateDevice",
        )?;
        self.aggregate_id = agg;

        // Aggregate device runs at the tap's rate (= tapped app's output rate).
        let sample_rate: f64 = get_property(agg, fourcc(b"nsrt")).unwrap_or(48000.0);

        // 3. IO proc on the aggregate device → captured audio comes to us.
        let mut proc_id: AudioDeviceIOProcID = std::ptr::null_mut();
        check(
            AudioDeviceCreateIOProcID(
                agg,
                io_proc,
                self as *mut _ as *mut c_void,
                &mut proc_id,
            ),
            "AudioDeviceCreateIOProcID",
        )?;
        self.io_proc_id = proc_id;

        // 4. AudioQueue playback to the default output device.
        let asbd = AudioStreamBasicDescription::stereo_f32(sample_rate);
        let mut queue: AudioQueueRef = std::ptr::null_mut();
        check(
            AudioQueueNewOutput(
                &asbd,
                aq_output_callback,
                self as *mut _ as *mut c_void,
                std::ptr::null(), // internal callback thread
                std::ptr::null(),
                0,
                &mut queue,
            ),
            "AudioQueueNewOutput",
        )?;
        self.output_queue = queue;

        for _ in 0..AQ_BUFFER_COUNT {
            let mut buf: AudioQueueBufferRef = std::ptr::null_mut();
            check(
                AudioQueueAllocateBuffer(queue, AQ_BUFFER_FRAMES * 8, &mut buf),
                "AudioQueueAllocateBuffer",
            )?;
            // Prime with silence.
            std::ptr::write_bytes((*buf).audio_data, 0, (*buf).audio_data_bytes_capacity as usize);
            (*buf).audio_data_byte_size = (*buf).audio_data_bytes_capacity;
            check(
                AudioQueueEnqueueBuffer(queue, buf, 0, std::ptr::null()),
                "AudioQueueEnqueueBuffer(prime)",
            )?;
            self.aq_buffers.push(buf);
        }

        check(AudioQueueStart(queue, std::ptr::null()), "AudioQueueStart")?;
        check(AudioDeviceStart(agg, proc_id), "AudioDeviceStart")?;
        Ok(())
    }

    /// Stops audio and destroys the tap + aggregate, restoring normal output.
    pub fn stop(&mut self) {
        unsafe {
            if self.aggregate_id != 0 && !self.io_proc_id.is_null() {
                AudioDeviceStop(self.aggregate_id, self.io_proc_id);
                AudioDeviceDestroyIOProcID(self.aggregate_id, self.io_proc_id);
                self.io_proc_id = std::ptr::null_mut();
            }
            if !self.output_queue.is_null() {
                AudioQueueStop(self.output_queue, true);
                AudioQueueDispose(self.output_queue, true);
                self.output_queue = std::ptr::null_mut();
            }
            self.aq_buffers.clear();
            if self.aggregate_id != 0 {
                AudioHardwareDestroyAggregateDevice(self.aggregate_id);
                self.aggregate_id = 0;
            }
            if self.tap_id != 0 {
                AudioHardwareDestroyProcessTap(self.tap_id);
                self.tap_id = 0;
            }
        }
    }

    /// Real-time IO thread: captured audio in, gain applied, ring buffer out.
    unsafe fn capture(&mut self, input: *const AudioBufferList) {
        self.callbacks.fetch_add(1, Ordering::Relaxed);
        if input.is_null() {
            return;
        }
        let abl = &*input;
        if abl.number_buffers == 0 {
            return;
        }
        self.mix_scratch.clear();
        if abl.number_buffers == 1 {
            // Interleaved (or mono): copy channels 1..=2 with gain.
            let buf = abl.buffers[0];
            if buf.data.is_null() || buf.number_channels == 0 {
                return;
            }
            let ch = buf.number_channels as usize;
            let total = (buf.data_byte_size / 4) as usize;
            let samples = std::slice::from_raw_parts(buf.data as *const f32, total);
            if ch == 2 {
                self.mix_scratch.extend_from_slice(samples);
            } else if ch == 1 {
                for &s in samples {
                    self.mix_scratch.push(s);
                    self.mix_scratch.push(s);
                }
            } else {
                // Take the first two channels of a multichannel buffer.
                let frames = total / ch;
                for i in 0..frames {
                    self.mix_scratch.push(samples[i * ch]);
                    self.mix_scratch.push(samples[i * ch + 1]);
                }
            }
        } else {
            // Non-interleaved: buffer per channel → weave to stereo.
            // (AudioBufferList is variadic; buffers[1] needs pointer math.)
            let bufs = abl.buffers.as_ptr();
            let l = *bufs;
            let r = *bufs.add(1);
            if l.data.is_null() || r.data.is_null() {
                return;
            }
            let frames = (l.data_byte_size / 4).min(r.data_byte_size / 4) as usize;
            let ls = std::slice::from_raw_parts(l.data as *const f32, frames);
            let rs = std::slice::from_raw_parts(r.data as *const f32, frames);
            self.mix_scratch.reserve(frames * 2);
            for i in 0..frames {
                self.mix_scratch.push(ls[i]);
                self.mix_scratch.push(rs[i]);
            }
        }

        if f32::from_bits(self.peak_bits.load(Ordering::Relaxed)) == 0.0 {
            let peak = self.mix_scratch.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            if peak > 0.0 {
                self.peak_bits.store(peak.to_bits(), Ordering::Relaxed);
            }
        }
        let scratch: &[f32] = &self.mix_scratch;
        self.ring.write(scratch);
    }

    /// AudioQueue playback thread: drain the ring buffer, then re-enqueue.
    unsafe fn aq_fill(&mut self, buf: AudioQueueBufferRef) {
        let samples = (*buf).audio_data as *mut f32;
        let count = ((*buf).audio_data_bytes_capacity / 4) as usize;
        let dst = std::slice::from_raw_parts_mut(samples, count);
        self.fill_playback(dst);
        (*buf).audio_data_byte_size = (*buf).audio_data_bytes_capacity;
        AudioQueueEnqueueBuffer(self.output_queue, buf, 0, std::ptr::null());
    }

    /// Next block of audio for the speakers: captured samples (silence if
    /// none are waiting) with the current volume applied.
    fn fill_playback(&mut self, dst: &mut [f32]) {
        self.ring.read(dst);
        // Gain is applied here, at the last moment before the speakers, so a
        // slider move is heard within a buffer or two instead of after
        // everything already queued upstream.
        self.played_gain = apply_gain_ramp(dst, self.played_gain, self.volume());
    }
}

impl Drop for AppVolumeNode {
    fn drop(&mut self) {
        self.stop();
    }
}

extern "C" fn io_proc(
    _device: AudioObjectID,
    _now: *const AudioTimeStamp,
    input: *const AudioBufferList,
    _input_time: *const AudioTimeStamp,
    _output: *mut AudioBufferList,
    _output_time: *const AudioTimeStamp,
    client: *mut c_void,
) -> OSStatus {
    unsafe {
        (*(client as *mut AppVolumeNode)).capture(input);
    }
    NO_ERR
}

extern "C" fn aq_output_callback(user: *mut c_void, _aq: AudioQueueRef, buf: AudioQueueBufferRef) {
    unsafe {
        (*(user as *mut AppVolumeNode)).aq_fill(buf);
    }
}

// ------------------------------------------------------------------ helpers

/// Scales interleaved stereo samples, gliding linearly from `from` to `to`
/// across the buffer so volume changes never click. Returns the gain the
/// buffer ended on (always `to`).
pub(crate) fn apply_gain_ramp(samples: &mut [f32], from: f32, to: f32) -> f32 {
    if from == to {
        if to != 1.0 {
            for s in samples.iter_mut() {
                *s *= to;
            }
        }
        return to;
    }
    let frames = (samples.len() / 2).max(1) as f32;
    let step = (to - from) / frames;
    for (i, frame) in samples.chunks_mut(2).enumerate() {
        let g = from + step * (i + 1) as f32;
        for s in frame {
            *s *= g;
        }
    }
    to
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_gain_scales_every_sample() {
        let mut buf = [1.0f32; 8];
        assert_eq!(apply_gain_ramp(&mut buf, 0.5, 0.5), 0.5);
        assert!(buf.iter().all(|&s| s == 0.5));
    }

    #[test]
    fn unity_gain_leaves_audio_untouched() {
        let mut buf = [0.3f32, -0.7, 0.1, 0.9];
        apply_gain_ramp(&mut buf, 1.0, 1.0);
        assert_eq!(buf, [0.3, -0.7, 0.1, 0.9]);
    }

    #[test]
    fn change_reaches_the_new_gain_within_one_buffer() {
        let mut buf = [1.0f32; 1024];
        let end = apply_gain_ramp(&mut buf, 1.0, 0.2);
        assert_eq!(end, 0.2);
        assert!((buf[1023] - 0.2).abs() < 1e-4);
    }

    #[test]
    fn ramp_is_smooth_and_keeps_left_right_equal() {
        let mut buf = [1.0f32; 512];
        apply_gain_ramp(&mut buf, 0.0, 2.0);
        for frame in buf.chunks(2) {
            assert_eq!(frame[0], frame[1]);
        }
        let per_frame = 2.0 / 256.0;
        for pair in buf.chunks(2).collect::<Vec<_>>().windows(2) {
            let jump = pair[1][0] - pair[0][0];
            assert!(jump > 0.0 && jump <= per_frame + 1e-5, "no clicks");
        }
    }

    #[test]
    fn mute_fades_to_exact_silence() {
        let mut buf = [1.0f32; 64];
        apply_gain_ramp(&mut buf, 1.0, 0.0);
        assert_eq!(buf[63], 0.0);
        let mut next = [1.0f32; 64];
        apply_gain_ramp(&mut next, 0.0, 0.0);
        assert!(next.iter().all(|&s| s == 0.0));
    }

    // ---- capture → ring → playback, driven with hand-built CoreAudio buffers

    fn node() -> Box<AppVolumeNode> {
        AppVolumeNode::new(&crate::procs::AudioApp {
            key: "test".into(),
            name: "Test".into(),
            pid: 1,
            icon_path: None,
            object_ids: vec![42],
        })
    }

    fn feed_interleaved(n: &mut AppVolumeNode, samples: &mut [f32], channels: u32) {
        let abl = AudioBufferList {
            number_buffers: 1,
            buffers: [AudioBuffer {
                number_channels: channels,
                data_byte_size: (samples.len() * 4) as u32,
                data: samples.as_mut_ptr() as *mut c_void,
            }],
        };
        unsafe { n.capture(&abl) };
    }

    fn feed_planar(n: &mut AppVolumeNode, left: &mut [f32], right: &mut [f32]) {
        #[repr(C)]
        struct TwoBuffers {
            number_buffers: u32,
            buffers: [AudioBuffer; 2],
        }
        let abl = TwoBuffers {
            number_buffers: 2,
            buffers: [
                AudioBuffer { number_channels: 1, data_byte_size: (left.len() * 4) as u32, data: left.as_mut_ptr() as *mut c_void },
                AudioBuffer { number_channels: 1, data_byte_size: (right.len() * 4) as u32, data: right.as_mut_ptr() as *mut c_void },
            ],
        };
        unsafe { n.capture(&abl as *const TwoBuffers as *const AudioBufferList) };
    }

    fn play(n: &mut AppVolumeNode, len: usize) -> Vec<f32> {
        let mut out = vec![9.0; len];
        n.fill_playback(&mut out);
        out
    }

    #[test]
    fn new_node_starts_at_100_percent_and_stopped() {
        let n = node();
        assert_eq!(n.volume(), 1.0);
        assert_eq!(n.object_ids(), &[42]);
        assert_eq!(n.stats(), (0, 0.0));
        assert!(!n.is_starved(std::time::Duration::ZERO), "not started yet");
        assert!(!n.wants_retry(std::time::Duration::ZERO));
    }

    #[test]
    fn stopping_a_node_that_never_started_is_safe() {
        let mut n = node();
        n.stop();
        n.stop();
    }

    #[test]
    fn stereo_passes_through_unchanged_at_100_percent() {
        let mut n = node();
        let mut input = [0.1, -0.1, 0.2, -0.2, 0.3, -0.3];
        feed_interleaved(&mut n, &mut input, 2);
        assert_eq!(play(&mut n, 6), input);
    }

    #[test]
    fn mono_is_duplicated_to_both_speakers() {
        let mut n = node();
        feed_interleaved(&mut n, &mut [0.5, -0.25], 1);
        assert_eq!(play(&mut n, 4), [0.5, 0.5, -0.25, -0.25]);
    }

    #[test]
    fn surround_keeps_only_front_left_and_right() {
        let mut n = node();
        let mut input = [0.1, 0.2, 0.9, 0.9, 0.9, 0.9, 0.3, 0.4, 0.9, 0.9, 0.9, 0.9];
        feed_interleaved(&mut n, &mut input, 6);
        assert_eq!(play(&mut n, 4), [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn planar_channels_are_interleaved() {
        let mut n = node();
        feed_planar(&mut n, &mut [0.1, 0.2, 0.3], &mut [-0.1, -0.2, -0.3]);
        assert_eq!(play(&mut n, 6), [0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);
    }

    #[test]
    fn planar_channels_of_different_length_use_the_shorter() {
        let mut n = node();
        feed_planar(&mut n, &mut [0.1, 0.2, 0.3], &mut [-0.1]);
        assert_eq!(play(&mut n, 4), [0.1, -0.1, 0.0, 0.0]);
    }

    #[test]
    fn half_volume_halves_the_output() {
        let mut n = node();
        n.set_initial_volume(0.5);
        feed_interleaved(&mut n, &mut [0.8, -0.8, 0.4, -0.4], 2);
        assert_eq!(play(&mut n, 4), [0.4, -0.4, 0.2, -0.2]);
    }

    #[test]
    fn double_volume_doubles_the_output() {
        let mut n = node();
        n.set_initial_volume(2.0);
        feed_interleaved(&mut n, &mut [0.25, -0.25], 2);
        assert_eq!(play(&mut n, 2), [0.5, -0.5]);
    }

    #[test]
    fn muted_node_outputs_exact_silence() {
        let mut n = node();
        n.set_initial_volume(0.0);
        feed_interleaved(&mut n, &mut [0.9; 64], 2);
        assert!(play(&mut n, 64).iter().all(|&s| s == 0.0));
    }

    #[test]
    fn volume_change_applies_to_audio_already_captured() {
        // The whole point of applying gain at playback: audio queued before
        // the slider moved is still played at the new volume.
        let mut n = node();
        feed_interleaved(&mut n, &mut [1.0; 2048], 2);
        n.set_volume(0.25);
        let first = play(&mut n, 1024);
        assert!((first[1023] - 0.25).abs() < 1e-4, "reached within one buffer");
        let second = play(&mut n, 1024);
        assert!(second.iter().all(|&s| s == 0.25));
    }

    #[test]
    fn volume_change_glides_without_a_jump() {
        let mut n = node();
        feed_interleaved(&mut n, &mut [1.0; 1024], 2);
        n.set_volume(0.0);
        let out = play(&mut n, 1024);
        assert!(out[0] > 0.99, "starts from the old volume");
        assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() <= 1.0 / 512.0 + 1e-5));
    }

    #[test]
    fn nothing_captured_plays_silence() {
        let mut n = node();
        assert!(play(&mut n, 256).iter().all(|&s| s == 0.0));
    }

    #[test]
    fn peak_and_callbacks_are_tracked() {
        let mut n = node();
        feed_interleaved(&mut n, &mut [0.0; 16], 2);
        assert_eq!(n.stats(), (1, 0.0), "silence does not count as audio");
        feed_interleaved(&mut n, &mut [0.0, -0.6, 0.2, 0.1], 2);
        assert_eq!(n.stats(), (2, 0.6));
    }

    #[test]
    fn peak_is_measured_before_volume_so_mute_is_not_starvation() {
        let mut n = node();
        n.set_initial_volume(0.0);
        n.started_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
        feed_interleaved(&mut n, &mut [0.5; 8], 2);
        assert!(!n.is_starved(std::time::Duration::from_secs(3)));
    }

    #[test]
    fn silent_tap_is_starved_only_after_the_grace_period() {
        let mut n = node();
        n.started_at = Some(std::time::Instant::now());
        feed_interleaved(&mut n, &mut [0.0; 8], 2);
        assert!(!n.is_starved(std::time::Duration::from_secs(3)));
        n.started_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(5));
        assert!(n.is_starved(std::time::Duration::from_secs(3)));
        assert!(n.wants_retry(std::time::Duration::from_secs(4)));
    }

    #[test]
    fn replacement_of_a_starved_tap_keeps_the_warning_but_waits_to_retry() {
        let mut n = node();
        n.set_replaces_starved();
        n.started_at = Some(std::time::Instant::now());
        assert!(n.is_starved(std::time::Duration::from_secs(3)));
        assert!(!n.wants_retry(std::time::Duration::from_secs(4)));
        feed_interleaved(&mut n, &mut [0.3; 8], 2);
        assert!(!n.is_starved(std::time::Duration::from_secs(3)), "audio arrived");
    }

    #[test]
    fn null_and_empty_buffers_are_ignored() {
        let mut n = node();
        unsafe { n.capture(std::ptr::null()) };
        let empty = AudioBufferList {
            number_buffers: 0,
            buffers: [AudioBuffer { number_channels: 0, data_byte_size: 0, data: std::ptr::null_mut() }],
        };
        unsafe { n.capture(&empty) };
        let no_data = AudioBufferList {
            number_buffers: 1,
            buffers: [AudioBuffer { number_channels: 2, data_byte_size: 64, data: std::ptr::null_mut() }],
        };
        unsafe { n.capture(&no_data) };
        assert!(play(&mut n, 16).iter().all(|&s| s == 0.0));
    }

    #[test]
    fn long_stream_stays_gapless_and_in_order() {
        // 10 s of 48 kHz audio in tap-sized chunks, read in playback-sized ones.
        let mut n = node();
        let mut next_in = 0u32;
        let mut expected = 0u32;
        for _ in 0..940 {
            let mut chunk: Vec<f32> = (0..1024).map(|i| ((next_in + i / 2) % 100_000) as f32).collect();
            next_in += 512;
            feed_interleaved(&mut n, &mut chunk, 2);
            for frame in play(&mut n, 1024).chunks(2) {
                assert_eq!(frame[0], frame[1]);
                assert_eq!(frame[0], (expected % 100_000) as f32);
                expected += 1;
            }
        }
    }

    #[test]
    fn stalled_playback_catches_up_instead_of_lagging() {
        let mut n = node();
        for block in 0..60u32 {
            feed_interleaved(&mut n, &mut [block as f32; 1024], 2);
        }
        // Playback resumes: it must be near the newest audio, not 0.6 s behind.
        let out = play(&mut n, 1024);
        assert!(out[0] >= 53.0, "skipped stale audio, got block {}", out[0]);
    }

    #[test]
    fn capture_and_playback_can_run_on_different_threads() {
        struct Shared(*mut AppVolumeNode);
        unsafe impl Send for Shared {}
        let mut n = node();
        let writer = Shared(&mut *n);
        let t = std::thread::spawn(move || {
            let w = writer;
            for _ in 0..2000 {
                feed_interleaved(unsafe { &mut *w.0 }, &mut [0.5; 512], 2);
            }
        });
        let reader: *mut AppVolumeNode = &mut *n;
        for i in 0..2000 {
            unsafe { (*reader).set_volume(if i % 2 == 0 { 0.5 } else { 2.0 }) };
            let mut out = [0.0f32; 512];
            unsafe { (*reader).fill_playback(&mut out) };
            assert!(out.iter().all(|s| s.is_finite() && (0.0..=1.0001).contains(s)));
        }
        t.join().unwrap();
        assert_eq!(n.stats().0, 2000);
    }

    #[test]
    fn gain_ramp_handles_odd_and_empty_buffers() {
        let mut empty: [f32; 0] = [];
        assert_eq!(apply_gain_ramp(&mut empty, 1.0, 0.5), 0.5);
        let mut odd = [1.0f32; 3];
        assert_eq!(apply_gain_ramp(&mut odd, 0.0, 1.0), 1.0);
        assert!(odd.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn gain_ramp_matches_slider_positions() {
        for pct in (0..=200).step_by(5) {
            let g = pct as f32 / 100.0;
            let mut buf = [0.5f32; 32];
            apply_gain_ramp(&mut buf, g, g);
            assert!(buf.iter().all(|&s| (s - 0.5 * g).abs() < 1e-6), "at {pct}%");
        }
    }

    /// Loudness (RMS) of what reaches the speakers for a 440 Hz tone
    /// captured at `level`, with the slider at `pct`.
    fn loudness_at(pct: u32, level: f32) -> f32 {
        let mut n = node();
        n.set_initial_volume(pct as f32 / 100.0);
        let mut tone: Vec<f32> = (0..4800)
            .flat_map(|i| {
                let s = level * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin();
                [s, s]
            })
            .collect();
        let mut heard = Vec::new();
        for chunk in tone.chunks_mut(1024) {
            feed_interleaved(&mut n, chunk, 2);
            heard.extend(play(&mut n, chunk.len()));
        }
        (heard.iter().map(|s| s * s).sum::<f32>() / heard.len() as f32).sqrt()
    }

    #[test]
    fn every_step_from_100_to_200_percent_is_louder() {
        let mut last = loudness_at(100, 0.2);
        for pct in (110..=200).step_by(10) {
            let now = loudness_at(pct, 0.2);
            assert!(now > last * 1.04, "{pct}% ({now}) is not louder than the step before ({last})");
            last = now;
        }
    }

    #[test]
    fn two_hundred_percent_is_twice_as_loud_as_normal() {
        let normal = loudness_at(100, 0.2);
        let boosted = loudness_at(200, 0.2);
        assert!((boosted / normal - 2.0).abs() < 1e-3, "ratio {}", boosted / normal);
        let db = 20.0 * (boosted / normal).log10();
        assert!((db - 6.02).abs() < 0.05, "+{db} dB");
    }

    #[test]
    fn loudness_tracks_the_slider_across_the_whole_range() {
        let normal = loudness_at(100, 0.2);
        for pct in (0..=200).step_by(25) {
            let ratio = loudness_at(pct, 0.2) / normal;
            assert!((ratio - pct as f32 / 100.0).abs() < 1e-3, "{pct}% gave {ratio}×");
        }
    }

    #[test]
    fn boost_is_not_capped_by_the_engine_even_for_loud_audio() {
        // Full-scale input at 200% leaves the engine at 2.0 peak: nothing in
        // VolumeWizard limits a boost (the output device clips beyond 1.0).
        let mut n = node();
        n.set_initial_volume(2.0);
        feed_interleaved(&mut n, &mut [1.0, -1.0, 1.0, -1.0], 2);
        assert_eq!(play(&mut n, 4), [2.0, -2.0, 2.0, -2.0]);
    }

    #[test]
    fn error_codes_are_readable() {
        assert_eq!(oss("x", fourcc(b"what") as i32), format!("x failed: OSStatus {} (what)", fourcc(b"what") as i32));
        assert!(oss("x", -50).contains("-50"));
        assert!(check(0, "ok").is_ok());
        assert!(check(-1, "bad").unwrap_err().starts_with("bad failed"));
    }
}

fn oss(what: &str, status: OSStatus) -> String {
    let bytes = status.to_be_bytes();
    let code = bytes
        .iter()
        .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '?' })
        .collect::<String>();
    format!("{what} failed: OSStatus {status} ({code})")
}

fn check(status: OSStatus, what: &str) -> Result<(), String> {
    if status == NO_ERR {
        Ok(())
    } else {
        Err(oss(what, status))
    }
}
