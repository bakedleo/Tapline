//! H.264 with the decoder of Windows, without its delay for reordering. With a device it decodes on the
//! graphics card into textures, without one on the processor.

use std::mem::ManuallyDrop;
use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_core::{Error, Interface, Result};

/// The largest picture the decoder of Windows makes is 4096 x 2304.
const MAX_SIDE: u32 = 4096;

/// The look of the decoded pictures.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Layout {
    /// of the memory: a few more than there is to see
    pub width: u32,
    pub height: u32,
    /// the bytes of a row
    pub stride: u32,
    /// the part to show
    pub visible: RECT,
    pub is_full_range: bool,
    /// the colours of standard definition (BT.601)
    pub is_601: bool,
}

impl Layout {
    pub fn size(&self) -> (u32, u32) {
        let side = |from: i32, to: i32| (to - from).max(1) as u32;
        (side(self.visible.left, self.visible.right), side(self.visible.top, self.visible.bottom))
    }
}

pub enum Pixels {
    /// NV12: the brightness, then the colours with half as many rows
    Memory(Vec<u8>),
    /// on the graphics card, an entry of an array
    Texture(ID3D11Texture2D, u32),
}

pub struct Picture {
    pub pixels: Pixels,
    pub layout: Layout,
    /// that of [`Decoder::decode`]
    pub time: i64,
    /// the memory belongs to the decoder again when this goes
    _sample: Option<IMFSample>,
}

pub struct Decoder {
    transform: IMFTransform,
    layout: Layout,
    /// the decoder brings its own memory
    has_samples: bool,
    sample_size: u32,
    is_on_card: bool,
}

fn failed(text: &str) -> Error {
    Error::new(E_FAIL, text)
}

impl Decoder {
    /// Media Foundation has to be started. `device`: the graphics card which decodes and shows.
    pub fn new(device: Option<&ID3D11Device>) -> Result<Self> {
        // SAFETY: COM calls with valid arguments; the transform is used by this thread only
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let attributes = transform.GetAttributes()?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            if let Some(device) = device {
                if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                    return Err(E_NOTIMPL.into());
                }
                let (mut token, mut manager) = (0, None);
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager: IMFDXGIDeviceManager = manager.ok_or_else(|| failed("no device manager"))?;
                manager.ResetDevice(device, token)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            transform.SetInputType(0, &input, 0)?;
            let mut decoder = Self {
                transform,
                layout: Layout::default(),
                has_samples: false,
                sample_size: 0,
                is_on_card: device.is_some(),
            };
            decoder.choose_output()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    pub fn is_on_card(&self) -> bool {
        self.is_on_card
    }

    /// Takes NV12, and reads what the pictures look like. Again after each change.
    fn choose_output(&mut self) -> Result<()> {
        // SAFETY: COM calls with valid arguments; the blob gets as many bytes as it has room for
        unsafe {
            let mut index = 0;
            let kind = loop {
                let kind = self.transform.GetOutputAvailableType(0, index)?;
                if kind.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    break kind;
                }
                index += 1;
            };
            self.transform.SetOutputType(0, &kind, 0)?;
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
                return Err(failed("a picture of an impossible size"));
            }
            let stride = kind.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width);
            let mut area = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut(
                (&raw mut area).cast::<u8>(),
                std::mem::size_of::<MFVideoArea>(),
            );
            let whole = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
            let mut visible = whole;
            if kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None).is_ok() {
                let (left, top) = (i32::from(area.OffsetX.value), i32::from(area.OffsetY.value));
                let part = RECT {
                    left,
                    top,
                    right: left.saturating_add(area.Area.cx),
                    bottom: top.saturating_add(area.Area.cy),
                };
                let is_inside =
                    left >= 0 && top >= 0 && part.right <= whole.right && part.bottom <= whole.bottom;
                if is_inside && part.right > left && part.bottom > top {
                    visible = part;
                }
            }
            self.layout = Layout {
                width,
                height,
                stride: if (width..=2 * MAX_SIDE).contains(&stride) { stride } else { width },
                visible,
                is_full_range: kind.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok()
                    == Some(MFNominalRange_0_255.0 as u32),
                is_601: kind.GetUINT32(&MF_MT_YUV_MATRIX).ok() == Some(MFVideoTransferMatrix_BT601.0 as u32),
            };
            let info = self.transform.GetOutputStreamInfo(0)?;
            let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            self.has_samples = info.dwFlags & provides as u32 != 0;
            self.sample_size = info.cbSize.max(self.layout.stride * height * 3 / 2);
        }
        Ok(())
    }

    /// The next picture, if there is one.
    fn next(&mut self) -> Result<Option<Picture>> {
        // (a change of the format comes before the pictures with it; twice in a row is one too many)
        for _ in 0..4 {
            // SAFETY: COM calls with valid arguments; what the transform puts into the buffer is taken out
            // of it exactly once
            unsafe {
                let sample = if self.has_samples {
                    None
                } else {
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&MFCreateMemoryBuffer(self.sample_size)?)?;
                    Some(sample)
                };
                let mut buffers =
                    [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(sample), ..Default::default() }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let [buffer] = buffers;
                let sample = ManuallyDrop::into_inner(buffer.pSample);
                drop(ManuallyDrop::into_inner(buffer.pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.choose_output()?;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                return self.picture(sample.ok_or_else(|| failed("no picture"))?).map(Some);
            }
        }
        Err(failed("the format changes all the time"))
    }

    fn picture(&self, sample: IMFSample) -> Result<Picture> {
        let layout = self.layout;
        // SAFETY: COM calls with valid arguments; the memory is only read while it's locked, and only as
        // much as the buffer says it has
        unsafe {
            let time = sample.GetSampleTime().unwrap_or(0);
            if self.is_on_card {
                let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
                let mut texture: Option<ID3D11Texture2D> = None;
                buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
                let texture = texture.ok_or_else(|| failed("no texture"))?;
                let pixels = Pixels::Texture(texture, buffer.GetSubresourceIndex()?);
                return Ok(Picture { pixels, layout, time, _sample: Some(sample) });
            }
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut data, mut size) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut data, None, Some(&mut size))?;
            let needed = (layout.stride * layout.height * 3 / 2) as usize;
            let pixels = if data.is_null() || (size as usize) < needed {
                None
            } else {
                Some(std::slice::from_raw_parts(data, needed).to_vec())
            };
            buffer.Unlock()?;
            let pixels = Pixels::Memory(pixels.ok_or_else(|| failed("a picture that is too small"))?);
            Ok(Picture { pixels, layout, time, _sample: None })
        }
    }

    /// `frame`: with start codes; `time`: any number, it comes back with the picture.
    pub fn decode(&mut self, frame: &[u8], time: i64, pictures: &mut Vec<Picture>) -> Result<()> {
        let size = u32::try_from(frame.len()).map_err(|_| failed("a frame that is too large"))?;
        // SAFETY: COM calls with valid arguments; the buffer has room for the whole frame
        let sample = unsafe {
            let buffer = MFCreateMemoryBuffer(size)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(frame.as_ptr(), data, frame.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(size)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample
        };
        // SAFETY: as above
        if let Err(e) = unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            if e.code() != MF_E_NOTACCEPTING {
                return Err(e);
            }
            // it wants to get rid of its pictures first
            while let Some(picture) = self.next()? {
                pictures.push(picture);
            }
            // SAFETY: as above
            unsafe { self.transform.ProcessInput(0, &sample, 0)? };
        }
        self.poll(pictures)
    }

    /// What has become ready meanwhile: the decoder has threads of its own, and now and then a picture isn't
    /// there yet when [`Self::decode`] comes back.
    pub fn poll(&mut self, pictures: &mut Vec<Picture>) -> Result<()> {
        while let Some(picture) = self.next()? {
            pictures.push(picture);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Libraries, test_media};
    use std::time::{Duration, Instant};

    /// How many frames stay in the decoder, also after a while.
    fn held(frames: &[Vec<u8>], change: impl Fn(&mut Vec<u8>)) -> usize {
        let mut decoder = Decoder::new(None).unwrap();
        let mut most = 0;
        let (mut given, mut got) = (0, 0);
        for frame in frames {
            let mut frame = frame.clone();
            change(&mut frame);
            let mut pictures = Vec::new();
            decoder.decode(&frame, given, &mut pictures).unwrap();
            let end = Instant::now() + Duration::from_millis(if got == 0 { 100 } else { 10 });
            while pictures.is_empty() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
                decoder.poll(&mut pictures).unwrap();
            }
            given += 1;
            got += pictures.len();
            most = most.max(given as usize - got);
        }
        most
    }

    #[test]
    fn holds_nothing_back() {
        let _libraries = Libraries::start().unwrap();
        for (profile, before) in [(66, 0), (77, 1), (100, 1)] {
            let frames = test_media::video_with(320, 180, 60, 500_000, profile).unwrap();
            assert_eq!(held(&frames, |_| {}), before, "profile {profile}");
            // as an avcC has them
            let units = |frame: &[u8]| -> Vec<Vec<u8>> {
                let starts: Vec<usize> =
                    (0..frame.len().min(400)).filter(|i| frame[*i..].starts_with(&[0, 0, 0, 1])).collect();
                let ends = starts.iter().skip(1).copied().chain([frame.len()]);
                starts.iter().zip(ends).map(|(from, to)| frame[from + 4..to].to_vec()).collect()
            };
            let change = |frame: &mut Vec<u8>| {
                let mut out = Vec::new();
                let units = units(frame);
                let find = |kind: u8| units.iter().find(|unit| unit[0] & 0x1F == kind);
                if let (Some(sps), Some(pps)) = (find(7), find(8)) {
                    let mut avcc = vec![1, 0, 0, 0, 0xFF, 0xE1];
                    avcc.extend((sps.len() as u16).to_be_bytes());
                    avcc.extend(sps);
                    avcc.push(1);
                    avcc.extend((pps.len() as u16).to_be_bytes());
                    avcc.extend(pps);
                    out = crate::bitstream::parameters(&avcc).unwrap().0;
                }
                for unit in units.iter().filter(|unit| !matches!(unit[0] & 0x1F, 7..=9)) {
                    out.extend([0, 0, 0, 1]);
                    out.extend(unit);
                }
                *frame = out;
            };
            assert_eq!(held(&frames, change), 0, "profile {profile}");
        }
    }
}
