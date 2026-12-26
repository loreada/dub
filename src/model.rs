//! Dub's own voice model: sound in, one of 26 commands or "nothing" out. It runs on the processor.
//!
//! 1. `picture`: the sound becomes a picture, 40 pitch bands high and 100 columns per second.
//! 2. `answers`: layers slide over the picture. Early ones see single sounds, later ones the whole
//!    sentence, so the order of the words counts.
//! 3. The columns are summed up into one, and 27 numbers come out: the highest is the answer.
//!
//! The numbers in `commands.bin` were learned in training; the steps here must be the same as there.

#![allow(clippy::chunks_exact_to_as_chunks)] // rows and columns read the same everywhere

use crate::voice::Said;

const WINDOW: usize = 400;
const STEP: usize = 160;
const FFT: usize = 512;
const BANDS: usize = 40;
const WIDTH: usize = 128;
/// Five seconds, the longest piece `Splitter` gives out.
const LENGTH: usize = 5 * 16000;
const COLUMNS: usize = 1 + (LENGTH - WINDOW) / STEP;
/// The first layer takes every second column.
const HALF: usize = COLUMNS / 2;
/// How far apart the columns are that each block looks at.
const SPREADS: [usize; 8] = [1, 1, 2, 2, 4, 4, 8, 8];

/// The answers in the order of the training; what comes after them is "nothing".
const COMMANDS: [(&str, Said); 26] = [
    ("Dub, record 10 seconds", Said::Record(Some(10))),
    ("Dub, record 15 seconds", Said::Record(Some(15))),
    ("Dub, record 20 seconds", Said::Record(Some(20))),
    ("Dub, record 30 seconds", Said::Record(Some(30))),
    ("Dub, record 45 seconds", Said::Record(Some(45))),
    ("Dub, record 60 seconds", Said::Record(Some(60))),
    ("Dub, record 90 seconds", Said::Record(Some(90))),
    ("Dub, record 1 minute", Said::Record(Some(60))),
    ("Dub, record 2 minutes", Said::Record(Some(120))),
    ("Dub, record 3 minutes", Said::Record(Some(180))),
    ("Dub, record 4 minutes", Said::Record(Some(240))),
    ("Dub, record 5 minutes", Said::Record(Some(300))),
    ("Dub, record until I stop", Said::Record(None)),
    ("Dub, save that", Said::Save(30)),
    ("Dub, save 10 seconds", Said::Save(10)),
    ("Dub, save 15 seconds", Said::Save(15)),
    ("Dub, save 20 seconds", Said::Save(20)),
    ("Dub, save 30 seconds", Said::Save(30)),
    ("Dub, save 45 seconds", Said::Save(45)),
    ("Dub, save 60 seconds", Said::Save(60)),
    ("Dub, save 90 seconds", Said::Save(90)),
    ("Dub, save 1 minute", Said::Save(60)),
    ("Dub, save 2 minutes", Said::Save(120)),
    ("Dub, stop", Said::Stop),
    ("Dub, screenshot", Said::Shot),
    ("Dub, record", Said::HowLong),
];

struct Layer {
    weights: Vec<f32>,
    offsets: Vec<f32>,
}

pub struct Model {
    window: Vec<f32>,
    filters: Vec<Vec<f32>>,
    /// The turns of the Fourier transform: cosine and sine of each step around the circle.
    turns: Vec<(f32, f32)>,
    first: Layer,
    /// Per block: along the time, then twice across the channels.
    blocks: Vec<[Layer; 3]>,
    /// Which columns matter.
    column: Layer,
    last: Layer,
}

impl Model {
    pub fn new() -> Model {
        let mut numbers = include_bytes!("commands.bin").as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b));
        let mut layer = |weights: usize, offsets: usize| Layer {
            weights: numbers.by_ref().take(weights).collect(),
            offsets: numbers.by_ref().take(offsets).collect(),
        };
        Model {
            window: (0..WINDOW)
                .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (WINDOW - 1) as f32).cos())
                .collect(),
            filters: filters(),
            turns: (0..FFT / 2)
                .map(|i| (-std::f32::consts::TAU * i as f32 / FFT as f32).sin_cos())
                .map(|(sin, cos)| (cos, sin))
                .collect(),
            first: layer(WIDTH * BANDS * 5, WIDTH),
            blocks: SPREADS
                .iter()
                .map(|_| [layer(WIDTH * 9, WIDTH), layer(WIDTH * WIDTH, WIDTH), layer(WIDTH * WIDTH, WIDTH)])
                .collect(),
            column: layer(WIDTH, 1),
            last: layer((COMMANDS.len() + 1) * WIDTH * 2, COMMANDS.len() + 1),
        }
    }

    /// The command in the samples, or None for "nothing".
    pub fn hear(&self, samples: &[f32]) -> Option<(&'static str, Said)> {
        let answers = self.answers(samples);
        let best = (0..answers.len()).max_by(|a, b| answers[*a].total_cmp(&answers[*b]))?;
        COMMANDS.get(best).copied()
    }

    /// One number per answer.
    fn answers(&self, samples: &[f32]) -> Vec<f32> {
        let (picture, real) = self.picture(samples);
        let real = real.div_ceil(2).min(HALF);

        let mut x = vec![0f32; WIDTH * HALF];
        for (c, row) in x.chunks_exact_mut(HALF).enumerate() {
            row.fill(self.first.offsets[c]);
            for (b, band) in picture.chunks_exact(COLUMNS).enumerate() {
                for k in 0..5 {
                    let w = self.first.weights[(c * BANDS + b) * 5 + k];
                    for (t, r) in row.iter_mut().enumerate() {
                        // Two columns of padding on the left; past the right end there is nothing.
                        if let Some(v) = (2 * t + k).checked_sub(2).and_then(|i| band.get(i)) {
                            *r += w * v;
                        }
                    }
                }
            }
        }
        relu(&mut x);

        for ([along, mix1, mix2], spread) in self.blocks.iter().zip(SPREADS) {
            let mut y = slide(&x, along, spread);
            y = mix(&y, mix1);
            relu(&mut y);
            y = mix(&y, mix2);
            // The input is added back, so nothing gets lost.
            x.iter_mut().zip(&y).for_each(|(x, y)| *x += y);
            relu(&mut x);
        }

        // Only the columns with real sound count: their weighted sum, and the highest value of each channel.
        let mut share = mix(&x, &self.column);
        share.truncate(real);
        softmax(&mut share);
        let rows = || x.chunks_exact(HALF).map(|row| &row[..real]);
        let sum = rows().map(|row| row.iter().zip(&share).map(|(v, s)| v * s).sum::<f32>());
        let top = rows().map(|row| row.iter().copied().fold(0f32, f32::max));
        let seen: Vec<f32> = sum.chain(top).collect();
        self.last
            .weights
            .chunks_exact(seen.len())
            .zip(&self.last.offsets)
            .map(|(w, o)| o + w.iter().zip(&seen).map(|(w, v)| w * v).sum::<f32>())
            .collect()
    }

    /// The picture, band after band, and how many of its columns hold real sound. Each band is
    /// moved around 0, so a loud or dull microphone makes no difference.
    fn picture(&self, samples: &[f32]) -> (Vec<f32>, usize) {
        let samples = &samples[..samples.len().min(LENGTH)];
        let real = 1 + samples.len().saturating_sub(WINDOW) / STEP;
        let mut out = vec![0f32; BANDS * COLUMNS];
        for t in 0..real {
            let mut wave = [(0f32, 0f32); FFT];
            for ((w, s), v) in wave.iter_mut().zip(&samples[(t * STEP).min(samples.len())..]).zip(&self.window) {
                w.0 = s * v;
            }
            self.fourier(&mut wave);
            for (b, filter) in self.filters.iter().enumerate() {
                let power: f32 = filter.iter().zip(&wave).map(|(f, (re, im))| f * (re * re + im * im)).sum();
                out[b * COLUMNS + t] = (power + 1e-6).ln();
            }
        }
        for band in out.chunks_exact_mut(COLUMNS) {
            let mean = band[..real].iter().sum::<f32>() / real as f32;
            band[..real].iter_mut().for_each(|v| *v = (*v - mean) / 3.0);
        }
        (out, real)
    }

    /// The fast Fourier transform: which pitches are in the wave.
    fn fourier(&self, wave: &mut [(f32, f32); FFT]) {
        for i in 0..FFT {
            let j = i.reverse_bits() >> (usize::BITS - FFT.trailing_zeros());
            if i < j {
                wave.swap(i, j);
            }
        }
        let mut half = 1;
        while half < FFT {
            for part in wave.chunks_exact_mut(half * 2) {
                let (low, high) = part.split_at_mut(half);
                for (i, (a, b)) in low.iter_mut().zip(high).enumerate() {
                    let (cos, sin) = self.turns[i * (FFT / 2 / half)];
                    let t = (b.0 * cos - b.1 * sin, b.0 * sin + b.1 * cos);
                    *b = (a.0 - t.0, a.1 - t.1);
                    *a = (a.0 + t.0, a.1 + t.1);
                }
            }
            half *= 2;
        }
    }
}

/// 40 triangles between 60 and 7600 Hz, close together at low pitches like our ears.
fn filters() -> Vec<Vec<f32>> {
    let mel = |hz: f64| 2595.0 * (1.0 + hz / 700.0).log10();
    let step = (mel(7600.0) - mel(60.0)) / (BANDS + 1) as f64;
    let edge = |i: usize| 700.0 * (10f64.powf((mel(60.0) + step * i as f64) / 2595.0) - 1.0);
    (0..BANDS)
        .map(|b| {
            let (low, middle, high) = (edge(b), edge(b + 1), edge(b + 2));
            (0..=FFT / 2)
                .map(|i| i as f64 * 16000.0 / FFT as f64)
                .map(|hz| ((hz - low) / (middle - low)).min((high - hz) / (high - middle)).max(0.0) as f32)
                .collect()
        })
        .collect()
}

/// Every channel looks along the time: at nine columns, `spread` apart.
fn slide(x: &[f32], layer: &Layer, spread: usize) -> Vec<f32> {
    let mut out = vec![0f32; x.len()];
    for (c, (row, from)) in out.chunks_exact_mut(HALF).zip(x.chunks_exact(HALF)).enumerate() {
        row.fill(layer.offsets[c]);
        for k in 0..9 {
            let (right, left) = ((k * spread).saturating_sub(4 * spread), (4 * spread).saturating_sub(k * spread));
            add(&mut row[left..], &from[right..], layer.weights[c * 9 + k]);
        }
    }
    out
}

/// Every new channel is a mixture of all the old ones, column by column.
fn mix(x: &[f32], layer: &Layer) -> Vec<f32> {
    let mut out = vec![0f32; layer.offsets.len() * HALF];
    for ((row, weights), offset) in
        out.chunks_exact_mut(HALF).zip(layer.weights.chunks_exact(WIDTH)).zip(&layer.offsets)
    {
        row.fill(*offset);
        for (from, w) in x.chunks_exact(HALF).zip(weights) {
            add(row, from, *w);
        }
    }
    out
}

fn add(row: &mut [f32], from: &[f32], w: f32) {
    row.iter_mut().zip(from).for_each(|(r, v)| *r += w * v);
}

fn relu(x: &mut [f32]) {
    x.iter_mut().for_each(|v| *v = v.max(0.0));
}

/// Turns any numbers into shares that add up to 1.
fn softmax(x: &mut [f32]) {
    let top = x.iter().copied().fold(f32::MIN, f32::max);
    x.iter_mut().for_each(|v| *v = (*v - top).exp());
    let sum: f32 = x.iter().sum();
    x.iter_mut().for_each(|v| *v /= sum);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::test_file;

    #[test]
    fn the_file_has_every_number() {
        let bytes = include_bytes!("commands.bin").len();
        let m = Model::new();
        let count = |l: &Layer| l.weights.len() + l.offsets.len();
        let used = count(&m.first) + m.blocks.iter().flatten().map(count).sum::<usize>() + count(&m.column) + count(&m.last);
        assert_eq!(used * 4, bytes);
        assert_eq!(m.last.offsets.len(), 27);
    }

    #[test]
    fn the_answers_are_those_of_the_training() {
        // Written by the training's own program for the same file.
        let want: Vec<f32> = include_str!("../voice/test/answers.txt").split_whitespace().map(|n| n.parse().unwrap()).collect();
        let got = Model::new().answers(&test_file("dub-record-five-minutes.wav"));
        assert_eq!(want.len(), got.len());
        for (g, w) in got.iter().zip(&want) {
            assert!((g - w).abs() < 0.01, "{got:?}\n{want:?}");
        }
    }

    #[test]
    fn odd_sounds_do_no_harm() {
        let m = Model::new();
        for n in [0, 1, 399, 400, 561, LENGTH, LENGTH + 999] {
            assert!(m.answers(&vec![0.0; n]).iter().all(|a| a.is_finite()), "{n}");
        }
        assert_eq!(m.hear(&vec![0.0; 16000]), None);
        assert_eq!(m.hear(&test_file("talk.wav")), None);
        assert_eq!(m.hear(&test_file("clicks.wav")), None);
    }
}
