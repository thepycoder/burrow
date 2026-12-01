//! The optional subtle sound (SPEC §6.7): a short synthesized two-note chime
//! when a thread that isn't on screen finishes or needs input. The audio
//! device is opened on first use; if there is none, the cue stays silent.

use rune::{AudioOutput, AudioOutputSpec, SampleFormat};

const RATE: u32 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Rising fifth.
    Finished,
    /// Two equal notes: something is waiting for you.
    NeedsInput,
}

#[derive(Default)]
pub struct Chime {
    out: Option<AudioOutput>,
    unavailable: bool,
}

impl Chime {
    pub fn play(&mut self, kind: Kind) {
        if self.unavailable {
            return;
        }
        if self.out.is_none() {
            let spec = AudioOutputSpec::new(SampleFormat::F32, RATE, 1)
                .app_name("Burrow")
                .stream_name("cue");
            match AudioOutput::open(spec) {
                Ok(o) => self.out = Some(o),
                Err(_) => {
                    self.unavailable = true;
                    return;
                }
            }
        }
        if let Some(out) = &self.out {
            let _ = out.push_f32(&samples(kind));
        }
    }
}

/// PCM for a cue: two soft sine notes with a fast attack and exponential decay.
pub fn samples(kind: Kind) -> Vec<f32> {
    let notes: [f32; 2] = match kind {
        Kind::Finished => [1318.5, 1975.5], // E6, B6
        Kind::NeedsInput => [880.0, 880.0], // A5, A5
    };
    let note_len = (RATE as f32 * 0.14) as usize;
    let mut out = Vec::with_capacity(note_len * 2);
    for f in notes {
        for i in 0..note_len {
            let t = i as f32 / RATE as f32;
            let attack = (t / 0.005).min(1.0);
            let env = attack * (-t * 22.0).exp();
            out.push(0.07 * env * (std::f32::consts::TAU * f * t).sin());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_is_short_and_quiet() {
        for k in [Kind::Finished, Kind::NeedsInput] {
            let s = samples(k);
            assert!(s.len() < RATE as usize / 2, "under half a second");
            assert!(s.iter().all(|x| x.abs() <= 0.07));
            assert!(s.last().unwrap().abs() < 0.01, "decays to silence");
        }
    }
}
