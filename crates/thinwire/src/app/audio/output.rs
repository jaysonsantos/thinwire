//! The speaker of voice notes, audio files, and the ringtone.
//!
//! GStreamer (ADR 0015) plays decoded samples through the audio sink of the
//! platform, and changes the rate and the channels to those of the device.
//! A build with no `video` feature has no GStreamer, so nothing plays there.

/// Decoded sound: interleaved samples from -1 to 1.
#[derive(Clone, PartialEq)]
pub(crate) struct Pcm {
    pub channels: u16,
    /// Samples of one channel in a second.
    pub rate: u32,
    /// The place of each channel, as the bits of WAVEFORMATEXTENSIBLE.
    /// Mono and stereo do not need it.
    pub mask: u64,
    pub samples: Vec<f32>,
}

impl std::fmt::Debug for Pcm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pcm({} ch, {} Hz)", self.channels, self.rate)
    }
}

/// How a sound goes on after its last sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repeat {
    Once,
    Forever,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "video"), expect(dead_code, reason = "nothing plays"))]
pub(crate) enum Progress {
    Playing,
    /// The speaker played the last sample.
    Finished,
    /// There is no speaker, or it stopped to work.
    Failed,
}

/// One sound that plays. A drop stops it at once.
#[cfg(not(feature = "video"))]
pub(crate) struct Output(std::convert::Infallible);

#[cfg(not(feature = "video"))]
impl Output {
    pub(crate) fn play(pcm: Pcm, repeat: Repeat) -> Result<Self, ()> {
        let _ = (pcm.mask, repeat);
        Err(())
    }

    pub(crate) fn progress(&mut self) -> Progress {
        match self.0 {}
    }
}

#[cfg(feature = "video")]
pub(crate) use gstreamer_output::Output;

#[cfg(feature = "video")]
mod gstreamer_output {
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    use super::{Pcm, Progress, Repeat};
    use crate::app::video::player::init;

    /// The samples go to the pipeline in blocks of a tenth of a second.
    const BLOCKS_IN_A_SECOND: u32 = 10;

    pub(crate) struct Output {
        pipeline: gst::Pipeline,
        speaker: gst::Element,
        progress: Progress,
    }

    impl Output {
        /// Open the default speaker and start. This call can wait for the
        /// sound system, so the UI thread does not make it.
        pub(crate) fn play(pcm: Pcm, repeat: Repeat) -> Result<Self, ()> {
            let speaker = gst_speaker()?;
            Self::play_on(speaker, pcm, repeat)
        }

        pub(super) fn play_on(speaker: gst::Element, pcm: Pcm, repeat: Repeat) -> Result<Self, ()> {
            let channels = usize::from(pcm.channels);
            if channels == 0
                || pcm.rate == 0
                || pcm.samples.is_empty()
                || !pcm.samples.len().is_multiple_of(channels)
            {
                return Err(());
            }
            let make = |name: &str| gst::ElementFactory::make(name).build().map_err(|_| ());
            let source = gst_app::AppSrc::builder()
                .caps(&caps(&pcm)?)
                .format(gst::Format::Time)
                .build();
            source.set_callbacks(feed(pcm, repeat));
            let (convert, resample) = (make("audioconvert")?, make("audioresample")?);
            let pipeline = gst::Pipeline::new();
            let line = [source.upcast_ref(), &convert, &resample, &speaker];
            pipeline.add_many(line).map_err(|_| ())?;
            gst::Element::link_many(line).map_err(|_| ())?;
            let output = Self {
                pipeline,
                speaker,
                progress: Progress::Playing,
            };
            // A failure here drops `output`, and that stops the pipeline.
            output
                .pipeline
                .set_state(gst::State::Playing)
                .map_err(|_| ())?;
            Ok(output)
        }

        pub(crate) fn progress(&mut self) -> Progress {
            let Some(bus) = self.pipeline.bus() else {
                return Progress::Failed;
            };
            while self.progress == Progress::Playing
                && let Some(message) = bus.pop()
            {
                // The text of GStreamer can name a device. It stays out.
                match message.view() {
                    gst::MessageView::Eos(_) => self.progress = Progress::Finished,
                    gst::MessageView::Error(_) => self.progress = Progress::Failed,
                    // `autoaudiosink` found no speaker: it warns, and then
                    // it plays into nothing.
                    gst::MessageView::Warning(_)
                        if message.src() == Some(self.speaker.upcast_ref()) =>
                    {
                        self.progress = Progress::Failed;
                    }
                    _ => {}
                }
            }
            self.progress
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }

    fn gst_speaker() -> Result<gst::Element, ()> {
        init().map_err(|_| ())?;
        gst::ElementFactory::make("autoaudiosink")
            .build()
            .map_err(|_| ())
    }

    fn caps(pcm: &Pcm) -> Result<gst::Caps, ()> {
        let mut caps = gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", i32::try_from(pcm.rate).map_err(|_| ())?)
            .field("channels", i32::from(pcm.channels));
        if pcm.channels > 2 {
            caps = caps.field("channel-mask", gst::Bitmask::new(pcm.mask));
        }
        Ok(caps.build())
    }

    /// Give the next block each time the pipeline wants one.
    fn feed(pcm: Pcm, repeat: Repeat) -> gst_app::AppSrcCallbacks {
        let channels = usize::from(pcm.channels);
        let block = (pcm.rate / BLOCKS_IN_A_SECOND).max(1) as usize * channels;
        let rate = u64::from(pcm.rate);
        let (mut at, mut played) = (0, 0u64);
        gst_app::AppSrcCallbacks::builder()
            .need_data(move |source, _| {
                if at == pcm.samples.len() {
                    if repeat == Repeat::Once {
                        let _ = source.end_of_stream();
                        return;
                    }
                    at = 0;
                }
                let end = (at + block).min(pcm.samples.len());
                let bytes: Vec<u8> = pcm.samples[at..end]
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect();
                let start = clock(played, rate);
                played += ((end - at) / channels) as u64;
                at = end;
                let mut buffer = gst::Buffer::from_slice(bytes);
                if let Some(buffer) = buffer.get_mut() {
                    buffer.set_pts(start);
                    buffer.set_duration(clock(played, rate) - start);
                }
                let _ = source.push_buffer(buffer);
            })
            .build()
    }

    /// The time of a sample, from the count and not from a sum, so a tone
    /// that repeats does not drift.
    fn clock(samples: u64, rate: u64) -> gst::ClockTime {
        let whole = samples / rate;
        let rest = samples % rate * 1_000_000_000 / rate;
        gst::ClockTime::from_nseconds(whole * 1_000_000_000 + rest)
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        use super::*;

        fn pcm(channels: u16, frames: usize) -> Pcm {
            let samples = (0..frames * usize::from(channels))
                .map(|index| (index % 100) as f32 / 100.0)
                .collect();
            Pcm {
                channels,
                rate: 8_000,
                mask: (1 << channels) - 1,
                samples,
            }
        }

        /// A speaker with no device. It plays in real time when `sync`.
        fn silent(sync: bool) -> gst::Element {
            init().expect("gstreamer");
            gst::ElementFactory::make("fakesink")
                .property("sync", sync)
                .build()
                .expect("fakesink")
        }

        fn end_of(output: &mut Output) -> Progress {
            let limit = Instant::now() + Duration::from_secs(10);
            while Instant::now() < limit {
                match output.progress() {
                    Progress::Playing => std::thread::sleep(Duration::from_millis(5)),
                    end => return end,
                }
            }
            Progress::Playing
        }

        #[test]
        fn a_sound_plays_in_real_time_and_ends() {
            let started = Instant::now();
            // 0.35 s: the last block is not a full one.
            let mut output =
                Output::play_on(silent(true), pcm(1, 2_800), Repeat::Once).expect("play");
            assert_eq!(end_of(&mut output), Progress::Finished);
            assert!(started.elapsed() >= Duration::from_millis(300));
        }

        #[test]
        fn every_sample_gets_to_the_speaker_in_order() {
            for channels in [1, 2, 6] {
                let sound = pcm(channels, 2_001);
                let heard = Arc::new(Mutex::new(Vec::new()));
                let sink = Arc::clone(&heard);
                init().expect("gstreamer");
                let speaker = gst_app::AppSink::builder().sync(false).build();
                speaker.set_callbacks(
                    gst_app::AppSinkCallbacks::builder()
                        .new_sample(move |speaker| {
                            let sample = speaker.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                            let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                            let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                            sink.lock().expect("lock").extend(
                                map.as_chunks::<4>()
                                    .0
                                    .iter()
                                    .map(|b| f32::from_le_bytes(*b)),
                            );
                            Ok(gst::FlowSuccess::Ok)
                        })
                        .build(),
                );
                let mut output =
                    Output::play_on(speaker.upcast(), sound.clone(), Repeat::Once).expect("play");
                assert_eq!(
                    end_of(&mut output),
                    Progress::Finished,
                    "{channels} channels"
                );
                assert_eq!(
                    *heard.lock().expect("lock"),
                    sound.samples,
                    "{channels} channels"
                );
            }
        }

        #[test]
        fn a_tone_repeats_until_it_is_dropped() {
            let blocks = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&blocks);
            let speaker = silent(true);
            speaker.static_pad("sink").expect("pad").add_probe(
                gst::PadProbeType::BUFFER,
                move |_, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    gst::PadProbeReturn::Ok
                },
            );
            // 0.1 s, so four blocks are more than one round.
            let mut output = Output::play_on(speaker, pcm(1, 800), Repeat::Forever).expect("play");
            let limit = Instant::now() + Duration::from_secs(10);
            while blocks.load(Ordering::SeqCst) < 4 && Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(output.progress(), Progress::Playing);
            let stopping = Instant::now();
            drop(output);
            assert!(stopping.elapsed() < Duration::from_millis(500));
            let after = blocks.load(Ordering::SeqCst);
            assert!(after >= 4);
            std::thread::sleep(Duration::from_millis(250));
            assert_eq!(blocks.load(Ordering::SeqCst), after, "a drop is silent");
        }

        #[test]
        fn a_sound_with_no_samples_or_no_channels_is_refused() {
            assert!(Output::play_on(silent(false), pcm(1, 0), Repeat::Once).is_err());
            assert!(Output::play_on(silent(false), pcm(0, 10), Repeat::Forever).is_err());
        }
    }
}
