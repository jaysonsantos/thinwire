//! The sound of a call that waits: the ringtone of an incoming call, and
//! the quiet tone while the other side rings (ADR 0019).
//!
//! The tones are made here, so the app ships no sound file. A thread of its
//! own opens the default speaker, so the window does not wait for it.

use std::num::NonZero;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rodio::buffer::SamplesBuffer;
use rodio::source::Source;
use rodio::{DeviceSinkBuilder, Player as Sink};

const RATE: u32 = 24_000;
/// How often the thread looks for the end of the ringing.
const STEP: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    /// Somebody calls this account.
    Incoming,
    /// The other side rings.
    Outgoing,
}

/// The tone that plays now. It stops when this is dropped.
#[derive(Default)]
pub(super) struct Ringer {
    tone: Option<Tone>,
    stop: Arc<AtomicBool>,
}

impl Ringer {
    /// Play `tone` again and again, or stop with `None`. Cheap when nothing
    /// changed.
    pub(super) fn set(&mut self, tone: Option<Tone>) {
        if self.tone == tone {
            return;
        }
        self.stop.store(true, Ordering::Release);
        self.tone = tone;
        let Some(tone) = tone else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Arc::clone(&stop);
        let started = std::thread::Builder::new()
            .name("thinwire-ring".into())
            .spawn(move || play(tone, &stop));
        if started.is_err() {
            tracing::warn!("the ringtone did not start");
        }
    }
}

impl Drop for Ringer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn play(tone: Tone, stop: &AtomicBool) {
    let Ok(mut output) = DeviceSinkBuilder::open_default_sink() else {
        tracing::warn!("no speaker for the ringtone");
        return;
    };
    // The end of the ringing drops the output on purpose.
    output.log_on_drop(false);
    let sink = Sink::connect_new(output.mixer());
    let (Some(channels), Some(rate)) = (NonZero::new(1), NonZero::new(RATE)) else {
        return;
    };
    sink.append(SamplesBuffer::new(channels, rate, samples(tone)).repeat_infinite());
    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(STEP);
    }
    sink.stop();
}

/// One period of the tone: the notes, then silence.
fn samples(tone: Tone) -> Vec<f32> {
    // Start and length in seconds, then the frequency.
    let (period, loudness, notes): (f32, f32, &[(f32, f32, f32)]) = match tone {
        Tone::Incoming => (
            2.4,
            0.22,
            &[
                (0.0, 0.28, 659.3),
                (0.2, 0.28, 784.0),
                (0.4, 0.5, 987.8),
                (0.9, 0.28, 784.0),
                (1.1, 0.5, 987.8),
            ],
        ),
        Tone::Outgoing => (4.0, 0.06, &[(0.0, 1.0, 425.0)]),
    };
    let mut out = vec![0.0; (period * RATE as f32) as usize];
    for &(start, length, frequency) in notes {
        let first = (start * RATE as f32) as usize;
        let count = (length * RATE as f32) as usize;
        for index in 0..count {
            let Some(slot) = out.get_mut(first + index) else {
                break;
            };
            let time = index as f32 / RATE as f32;
            // A short rise and fall, so a note makes no click.
            let edge = (time / 0.015).min((length - time) / 0.08).clamp(0.0, 1.0);
            *slot += (time * frequency * std::f32::consts::TAU).sin() * edge * loudness;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tone is not too loud, it begins and ends with silence, and it has
    /// a pause, so it repeats with no click.
    #[test]
    fn a_tone_repeats_with_no_click() {
        for tone in [Tone::Incoming, Tone::Outgoing] {
            let samples = samples(tone);
            assert!(samples.iter().all(|sample| sample.abs() <= 0.5), "{tone:?}");
            assert!(samples.iter().any(|sample| sample.abs() > 0.03), "{tone:?}");
            assert!(samples[0].abs() < 0.001, "{tone:?}");
            let pause = &samples[samples.len() - RATE as usize / 2..];
            assert!(pause.iter().all(|sample| *sample == 0.0), "{tone:?}");
        }
    }
}
