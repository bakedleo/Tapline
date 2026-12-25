//! Moving pictures and tones for the tests: encoded with what Windows has, and packed the way HLS has it.
//! Each second begins with a white flash and a short tone, so one can see and measure whether they fit.

use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_core::Result;

pub const FPS: u32 = match option_env!("TEST_FPS") {
    Some(text) => match text.as_bytes() {
        b"30" => 30,
        b"60" => 60,
        _ => panic!("TEST_FPS: 30 or 60"),
    },
    None => 25,
};
pub const SOUND_RATE: u32 = 44100;
pub const AAC_FRAME: usize = 1024;
/// Length of the flash in pictures, and of the tone.
const FLASH: u32 = 3;

/// NV12: bars which move, a white field at the start of each second, darker ones for the second itself.
pub fn picture(width: u32, height: u32, index: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut data = vec![128u8; w * h * 3 / 2];
    let is_flash = index % FPS < FLASH;
    let second = (index / FPS) as usize;
    for y in 0..h {
        let row = &mut data[y * w..][..w];
        for (x, dot) in row.iter_mut().enumerate() {
            let bar = ((x + index as usize * 4) / (w / 8).max(1)) % 8;
            *dot = 40 + (bar * 20) as u8;
            if is_flash && x * 4 > w && x * 4 < w * 3 && y * 4 > h && y * 4 < h * 3 {
                *dot = 235;
            }
            // one field per second, so a jump can be seen
            if y > h * 7 / 8 {
                *dot = if x * 60 / w <= second % 60 { 235 } else { 16 };
            }
        }
    }
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            let at = w * h + y * w + x * 2;
            data[at] = (64 + x * 256 / w) as u8;
            data[at + 1] = (64 + y * 256 / h) as u8;
        }
    }
    data
}

/// 16 bit stereo: a tone in the first tenth of each second. `pitch`: tells the renditions apart.
pub fn tones(seconds: u32, pitch: f32) -> Vec<i16> {
    (0..SOUND_RATE * seconds)
        .flat_map(|i| {
            let at = i % SOUND_RATE;
            let loud = if at < SOUND_RATE / 10 { 8000. } else { 0. };
            let value = (at as f32 / SOUND_RATE as f32 * pitch * std::f32::consts::TAU).sin() * loud;
            [value as i16; 2]
        })
        .collect()
}

struct Encoder {
    transform: IMFTransform,
    size: u32,
}

impl Encoder {
    /// Gives the units it has finished, with their times.
    fn next(&self, out: &mut Vec<(i64, Vec<u8>)>) -> Result<()> {
        loop {
            // SAFETY: COM calls with valid arguments; the sample is taken back exactly once
            unsafe {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.size)?)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    pSample: ManuallyDrop::new(Some(sample)),
                    ..Default::default()
                }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let [buffer] = buffers;
                let sample = ManuallyDrop::into_inner(buffer.pSample);
                drop(ManuallyDrop::into_inner(buffer.pEvents));
                match (result, sample) {
                    (Ok(()), Some(sample)) => {
                        let buffer = sample.ConvertToContiguousBuffer()?;
                        let (mut data, mut size) = (std::ptr::null_mut(), 0);
                        buffer.Lock(&mut data, None, Some(&mut size))?;
                        let bytes = std::slice::from_raw_parts(data, size as usize).to_vec();
                        buffer.Unlock()?;
                        out.push((sample.GetSampleTime()?, bytes));
                    }
                    (Err(e), _) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    (Err(e), _) => return Err(e),
                    _ => return Ok(()),
                }
            }
        }
    }

    fn put(&self, data: &[u8], time: i64, length: i64, out: &mut Vec<(i64, Vec<u8>)>) -> Result<()> {
        // SAFETY: COM calls with valid arguments; the buffer has room for the data
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(length)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        self.next(out)
    }

    fn end(&self, out: &mut Vec<(i64, Vec<u8>)>) -> Result<()> {
        // SAFETY: COM calls without requirements
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        self.next(out)
    }
}

/// H.264 with start codes, a key frame every second, no frames which refer to later ones. Media Foundation
/// has to be started.
pub fn video(width: u32, height: u32, frames: u32, bitrate: u32) -> Result<Vec<Vec<u8>>> {
    video_with(width, height, frames, bitrate, eAVEncH264VProfile_Main.0 as u32)
}

/// `profile`: 66 (baseline), 77 (main), 100 (high).
pub fn video_with(width: u32, height: u32, frames: u32, bitrate: u32, profile: u32) -> Result<Vec<Vec<u8>>> {
    let pair = |a: u32, b: u32| u64::from(a) << 32 | u64::from(b);
    // SAFETY: COM calls with valid arguments
    let encoder = unsafe {
        let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)?;
        let kind = |subtype| -> Result<IMFMediaType> {
            let kind = MFCreateMediaType()?;
            kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
            kind.SetUINT64(&MF_MT_FRAME_RATE, pair(FPS, 1))?;
            kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            Ok(kind)
        };
        let output = kind(&MFVideoFormat_H264)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
        output.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, FPS)?;
        transform.SetOutputType(0, &output, 0)?;
        transform.SetInputType(0, &kind(&MFVideoFormat_NV12)?, 0)?;
        let size = transform.GetOutputStreamInfo(0)?.cbSize.max(width * height * 2);
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Encoder { transform, size }
    };
    let mut out = Vec::new();
    let length = i64::from(10_000_000 / FPS);
    for i in 0..frames {
        encoder.put(&picture(width, height, i), i64::from(i) * length, length, &mut out)?;
    }
    encoder.end(&mut out)?;
    Ok(out.into_iter().map(|(_, data)| data).collect())
}

/// AAC-LC without headers.
pub fn sound(pcm: &[i16]) -> Result<Vec<Vec<u8>>> {
    // SAFETY: COM calls with valid arguments
    let encoder = unsafe {
        let transform: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
        let kind = |subtype| -> Result<IMFMediaType> {
            let kind = MFCreateMediaType()?;
            kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            kind.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SOUND_RATE)?;
            kind.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            kind.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            Ok(kind)
        };
        let input = kind(&MFAudioFormat_PCM)?;
        input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, SOUND_RATE * 4)?;
        let output = kind(&MFAudioFormat_AAC)?;
        output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 16000)?;
        transform.SetInputType(0, &input, 0)?;
        transform.SetOutputType(0, &output, 0)?;
        let size = transform.GetOutputStreamInfo(0)?.cbSize.max(8192);
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Encoder { transform, size }
    };
    let mut out = Vec::new();
    let mut time = 0;
    for part in pcm.chunks(AAC_FRAME * 2) {
        let bytes: Vec<u8> = part.iter().flat_map(|v| v.to_le_bytes()).collect();
        let length = part.len() as i64 / 2 * 10_000_000 / i64::from(SOUND_RATE);
        encoder.put(&bytes, time, length, &mut out)?;
        time += length;
    }
    encoder.end(&mut out)?;
    Ok(out.into_iter().map(|(_, data)| data).collect())
}

fn crc(data: &[u8]) -> u32 {
    data.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte) << 24, |crc, _| {
            if crc >> 31 != 0 { crc << 1 ^ 0x04C1_1DB7 } else { crc << 1 }
        })
    })
}

const PROGRAM: u16 = 0x1000;
const VIDEO: u16 = 0x100;

/// An MPEG transport stream with one video.
#[derive(Default)]
pub struct Transport {
    counters: [u8; 3],
    out: Vec<u8>,
}

impl Transport {
    fn packets(&mut self, pid: u16, counter: usize, data: &[u8], clock: Option<u64>) {
        let mut rest = data;
        let mut is_first = true;
        while !rest.is_empty() {
            let mut head = vec![
                0x47,
                (pid >> 8) as u8 | if is_first { 0x40 } else { 0 },
                pid as u8,
                0x10 | self.counters[counter],
            ];
            self.counters[counter] = (self.counters[counter] + 1) & 15;
            let mut field: Vec<u8> = Vec::new();
            if let Some(clock) = clock.filter(|_| is_first) {
                field.push(0x50);
                field.extend_from_slice(&(clock << 15 | 0x7E00).to_be_bytes()[2..]);
            }
            let has_field = !field.is_empty() || rest.len() < 184;
            if has_field {
                if field.is_empty() && rest.len() < 183 {
                    field.push(0);
                }
                let wanted = 183usize.saturating_sub(rest.len());
                field.resize(field.len().max(wanted), 0xFF);
                head[3] |= 0x20;
                head.push(field.len() as u8);
                head.append(&mut field);
            }
            let part = rest.len().min(188 - head.len());
            self.out.append(&mut head);
            self.out.extend_from_slice(&rest[..part]);
            rest = &rest[part..];
            is_first = false;
        }
    }

    fn table(&mut self, pid: u16, counter: usize, table: &[u8]) {
        let mut data = vec![0];
        data.extend_from_slice(table);
        data.extend(crc(table).to_be_bytes());
        data.resize(184, 0xFF);
        self.packets(pid, counter, &data, None);
    }

    /// Tables, which each segment begins with.
    pub fn begin(&mut self) {
        let [high, low] = (PROGRAM | 0xE000).to_be_bytes();
        self.table(0, 0, &[0, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, high, low]);
        let [high, low] = (VIDEO | 0xE000).to_be_bytes();
        self.table(
            PROGRAM,
            1,
            &[2, 0xB0, 18, 0, 1, 0xC1, 0, 0, high, low, 0xF0, 0, 0x1B, high, low, 0xF0, 0],
        );
    }

    /// `time`: at 90 kHz.
    pub fn frame(&mut self, data: &[u8], time: u64) {
        let stamp = [
            0x21 | (time >> 29) as u8 & 0x0E,
            (time >> 22) as u8,
            1 | (time >> 14) as u8,
            (time >> 7) as u8,
            1 | (time << 1) as u8,
        ];
        let mut unit = vec![0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5];
        unit.extend(stamp);
        // (each picture begins with a delimiter)
        if !data.starts_with(&[0, 0, 0, 1, 9]) {
            unit.extend([0, 0, 0, 1, 9, 0xF0]);
        }
        unit.extend_from_slice(data);
        self.packets(VIDEO, 2, &unit, Some(time.saturating_sub(9000)));
    }

    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
}

/// AAC with headers (ADTS), after the time in the way of HLS (an ID3 tag). `time`: at 90 kHz.
pub fn packed_sound(frames: &[Vec<u8>], time: u64) -> Vec<u8> {
    const OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp\0";
    let size = OWNER.len() as u8 + 8;
    let mut out = b"ID3\x04\0\0\0\0\0".to_vec();
    out.push(size + 10);
    out.extend(b"PRIV\0\0\0");
    out.extend([size, 0, 0]);
    out.extend(OWNER);
    out.extend(time.to_be_bytes());
    for frame in frames {
        let size = frame.len() + 7;
        // LC, 44100 Hz, stereo
        out.extend([
            0xFF,
            0xF1,
            0x50,
            0x80 | (size >> 11) as u8,
            (size >> 3) as u8,
            (size << 5) as u8 | 0x1F,
            0xFC,
        ]);
        out.extend_from_slice(frame);
    }
    out
}
