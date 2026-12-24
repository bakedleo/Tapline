//! Channel layout conversion as a matrix: identity, mono to both front speakers, downmix with
//! -3 dB folds (normalized so it can't clip), upmix to the matching speakers (others silent).

use super::format::{PcmFormat, speaker::*};

const MINUS_3_DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

pub struct ChannelMixer {
    src: usize,
    dst: usize,
    /// `dst` rows of `src` coefficients
    matrix: Vec<f32>,
    /// if each output channel is a copy of one input channel or silence (lossless): its source
    selection: Option<Vec<Option<usize>>>,
    identity: bool,
}

fn positions(format: &PcmFormat) -> Vec<u32> {
    let mask = format.mask();
    let mut result: Vec<u32> =
        (0..32).map(|bit| 1u32 << bit).filter(|bit| mask & bit != 0).take(format.channels.into()).collect();
    // channels beyond the mask have the position 0 (unknown)
    result.resize(format.channels.into(), 0);
    result
}

struct Builder {
    from: Vec<u32>,
    to: Vec<u32>,
    matrix: Vec<f32>,
}

impl Builder {
    fn output(&self, position: u32) -> Option<usize> {
        self.to.iter().position(|&p| p == position && p != 0)
    }

    fn add(&mut self, output: Option<usize>, input: usize, gain: f32) {
        if let Some(output) = output.filter(|&o| o < self.to.len()) {
            self.matrix[output * self.from.len() + input] += gain;
        }
    }

    fn pair(&mut self, input: usize, left: u32, right: u32, gain: f32) -> bool {
        let (left, right) = (self.output(left), self.output(right));
        if left.is_none() || right.is_none() {
            return false;
        }
        self.add(left, input, gain);
        self.add(right, input, gain);
        true
    }

    /// A speaker missing on the device goes to its neighbour, or to the front.
    fn fold(&mut self, input: usize, alternative: u32, front: u32) {
        if let Some(output) = self.output(alternative) {
            let shared = self.from.contains(&alternative);
            self.add(Some(output), input, if shared { MINUS_3_DB } else { 1. });
        } else {
            self.add(self.output(front), input, MINUS_3_DB);
        }
    }

    fn build(&mut self) {
        if self.from.len() == 1 {
            if !self.pair(0, FRONT_LEFT, FRONT_RIGHT, 1.) {
                self.add(self.output(FRONT_CENTER).or(Some(0)), 0, 1.);
            }
            return;
        }
        if self.to.len() == 1 {
            // mono device: the average of all channels but the LFE
            let inputs: Vec<usize> =
                (0..self.from.len()).filter(|&i| self.from[i] != LOW_FREQUENCY).collect();
            for &i in &inputs {
                self.add(Some(0), i, 1. / inputs.len() as f32);
            }
            return;
        }
        for i in 0..self.from.len() {
            let position = self.from[i];
            if let Some(direct) = self.output(position) {
                self.add(Some(direct), i, 1.);
                continue;
            }
            match position {
                // unknown position: same index, if the device has it
                0 => self.add(Some(i), i, 1.),
                FRONT_LEFT | FRONT_RIGHT => self.add(self.output(FRONT_CENTER), i, MINUS_3_DB),
                FRONT_CENTER => {
                    self.pair(i, FRONT_LEFT, FRONT_RIGHT, MINUS_3_DB);
                }
                BACK_LEFT => self.fold(i, SIDE_LEFT, FRONT_LEFT),
                BACK_RIGHT => self.fold(i, SIDE_RIGHT, FRONT_RIGHT),
                SIDE_LEFT => self.fold(i, BACK_LEFT, FRONT_LEFT),
                SIDE_RIGHT => self.fold(i, BACK_RIGHT, FRONT_RIGHT),
                BACK_CENTER => {
                    if !self.pair(i, BACK_LEFT, BACK_RIGHT, MINUS_3_DB)
                        && !self.pair(i, SIDE_LEFT, SIDE_RIGHT, MINUS_3_DB)
                    {
                        self.pair(i, FRONT_LEFT, FRONT_RIGHT, 0.5);
                    }
                }
                FRONT_LEFT_OF_CENTER => self.add(self.output(FRONT_LEFT), i, 1.),
                FRONT_RIGHT_OF_CENTER => self.add(self.output(FRONT_RIGHT), i, 1.),
                // the LFE (small speakers can't play it) and top speakers are dropped
                _ => {}
            }
        }
    }
}

impl ChannelMixer {
    pub fn new(from: &PcmFormat, to: &PcmFormat) -> Self {
        let (src, dst) = (usize::from(from.channels.max(1)), usize::from(to.channels.max(1)));
        let mut builder = Builder { from: positions(from), to: positions(to), matrix: vec![0.; src * dst] };
        builder.build();
        let mut matrix = builder.matrix;

        // downmixing adds channels: scale everything down so the sum can't clip
        let loudest = matrix.chunks_exact(src).map(|row| row.iter().sum::<f32>()).fold(0., f32::max);
        if loudest > 1.0001 {
            matrix.iter_mut().for_each(|k| *k /= loudest);
        }
        let selection: Option<Vec<Option<usize>>> = matrix
            .chunks_exact(src)
            .map(|row| {
                let mut used = row.iter().enumerate().filter(|(_, k)| **k != 0.);
                match (used.next(), used.next()) {
                    (None, _) => Some(None),
                    (Some((i, 1.)), None) => Some(Some(i)),
                    _ => None,
                }
            })
            .collect();
        let identity = src == dst
            && selection.as_ref().is_some_and(|map| map.iter().enumerate().all(|(o, s)| *s == Some(o)));
        Self { src, dst, matrix, selection, identity }
    }

    pub fn selection(&self) -> Option<&[Option<usize>]> {
        self.selection.as_deref()
    }

    pub fn process(&self, input: &[f32], output: &mut [f32]) {
        if self.identity {
            let n = input.len().min(output.len());
            output[..n].copy_from_slice(&input[..n]);
            return;
        }
        let frames = input.chunks_exact(self.src).zip(output.chunks_exact_mut(self.dst));
        if let Some(map) = &self.selection {
            for (i, o) in frames {
                for (o, source) in o.iter_mut().zip(map) {
                    *o = source.map_or(0., |s| i[s]);
                }
            }
            return;
        }
        for (i, o) in frames {
            for (o, row) in o.iter_mut().zip(self.matrix.chunks_exact(self.src)) {
                *o = row.iter().zip(i).map(|(k, s)| k * s).sum();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::format::SampleType;
    use super::*;

    fn mixer(from: u16, to: u16) -> ChannelMixer {
        let format = |channels| PcmFormat { channels, ..PcmFormat::stereo(48000, SampleType::Float32) };
        ChannelMixer::new(&format(from), &format(to))
    }

    fn k(m: &ChannelMixer, output: usize, input: usize) -> f32 {
        m.matrix[output * m.src + input]
    }

    #[test]
    fn mono_goes_to_both_front_speakers() {
        let m = mixer(1, 2);
        assert!(m.selection().is_some() && !m.identity);
        let mut out = [0.; 4];
        m.process(&[0.5, -0.25], &mut out);
        assert_eq!(out, [0.5, 0.5, -0.25, -0.25]);
        assert_eq!(mixer(1, 8).matrix, [1., 1., 0., 0., 0., 0., 0., 0.]);
    }

    #[test]
    fn stereo_layouts() {
        assert!(mixer(2, 2).identity);
        assert_eq!(mixer(2, 1).matrix, [0.5, 0.5]);
        let m = mixer(2, 6);
        assert_eq!(m.selection().unwrap(), [Some(0), Some(1), None, None, None, None]);
        let mut out = [9.; 6];
        m.process(&[0.1, 0.2], &mut out);
        assert_eq!(out, [0.1, 0.2, 0., 0., 0., 0.]);
    }

    #[test]
    fn surround_downmix_can_not_clip() {
        for channels in 3..=8 {
            let m = mixer(channels, 2);
            let mut out = [0.; 2];
            m.process(&vec![1.; channels.into()], &mut out);
            assert!(out.iter().all(|&v| v > 0.5 && v <= 1.0001), "{channels}: {out:?}");
            assert!(k(&m, 0, 0) > 0. && k(&m, 0, 1) == 0. && k(&m, 1, 0) == 0. && k(&m, 1, 1) > 0.);
        }
        // 5.1: center in both, LFE dropped, surrounds on their side
        let m = mixer(6, 2);
        assert!(k(&m, 0, 2) > 0. && k(&m, 0, 2) == k(&m, 1, 2));
        assert_eq!((k(&m, 0, 3), k(&m, 1, 3)), (0., 0.));
        assert!(k(&m, 0, 4) > 0. && k(&m, 1, 4) == 0. && k(&m, 1, 5) > 0.);
    }
}
