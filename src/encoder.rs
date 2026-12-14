//! The streamer side: BGRA frame -> NV12 -> H.264 or H.265 on the GPU.
//! If the GPU cannot do it, cpu_encoder.rs does.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use crate::d3d::{self, Converter};
use crate::lang::{t, tr};
use crate::protocol::{Codec, Packet, VideoInfo, now};
use crate::stats::Stats;
use crate::{cpu_encoder, spawn};

/// What to encode, how, and where to send the result.
pub struct Job {
    pub info: VideoInfo,
    /// Encode on the CPU even if the GPU can do it.
    pub cpu: bool,
    /// Can be changed on the fly, the encoder picks it up.
    pub bitrate: Arc<AtomicU32>,
    /// The source delivers frames more often than needed, the extra ones must be skipped.
    pub limit_fps: bool,
    /// Receives compressed frames.
    pub sink: Box<dyn FnMut(Packet) -> Result<()> + Send>,
    /// If someone has raised this flag, the next frame will be a keyframe.
    pub keyframe: Arc<AtomicBool>,
    pub stats: Arc<Stats>,
}

pub struct Frame {
    pub texture: Arc<ID3D11Texture2D>,
    pub captured: i64,
}

/// Everything that can arrive at the encoder thread. An `enum` in Rust can carry data,
/// and `match` makes us handle every variant.
pub enum Message {
    Frame(Frame),
    NeedInput,
    HaveOutput,
    Failed(anyhow::Error),
}

const POOL_SIZE: usize = 8;

/// If the screen does not change for this long, we repeat the last frame. Otherwise a new
/// viewer would see an empty window until something moves on the screen. It also makes
/// a still picture sharper: every repeat spends a new portion of the bitrate.
pub const IDLE: Duration = Duration::from_millis(100);

/// Takes frames from the source and passes them to the encoder.
pub struct FrameSender {
    device: ID3D11Device,
    size: (u32, u32),
    converter: Option<((u32, u32), Converter)>,
    pool: Vec<Arc<ID3D11Texture2D>>,
    messages: Sender<Message>,
    stats: Arc<Stats>,
    limiter: Option<Limiter>,
}

/// Lets through no more than the given number of frames per second.
struct Limiter {
    interval: i64,
    next: i64,
}

impl Limiter {
    fn new(fps: u32) -> Self {
        Self { interval: 10_000_000 / fps as i64, next: 0 }
    }

    fn allows(&mut self, time: i64) -> bool {
        if time < self.next {
            return false;
        }
        // We step along an even grid, not from the current frame: otherwise 100 FPS limited
        // to 60 would become 50. There is no need to catch up after a pause.
        self.next = (self.next + self.interval).max(time - self.interval);
        true
    }
}

impl FrameSender {
    /// Creates the encoder in a separate thread.
    pub fn start(device: ID3D11Device, job: Job) -> Result<Self> {
        let size = job.info.size;
        let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        let pool = (0..POOL_SIZE)
            .map(|_| d3d::create_texture(&device, size, DXGI_FORMAT_NV12, bind).map(Arc::new))
            .collect::<Result<_>>()?;

        let (messages, inbox) = channel();
        let sender = Self {
            device: device.clone(),
            size,
            converter: None,
            pool,
            messages: messages.clone(),
            stats: job.stats.clone(),
            limiter: job.limit_fps.then(|| Limiter::new(job.info.fps)),
        };
        spawn(tr("encoder", "кодировщик"), move || {
            if job.cpu {
                return cpu_encoder::run(&device, job, &inbox);
            }
            let (encoder, name) = find_gpu_encoder(job.info.codec)?;
            println!("{}", t!("Encoder: {name}", "Кодировщик: {name}"));
            encode_loop(device, &encoder, job, messages, inbox)
        });
        Ok(sender)
    }

    pub fn submit(&mut self, source: &ID3D11Texture2D) -> Result<()> {
        let captured = now();
        if self.limiter.as_mut().is_some_and(|limiter| !limiter.allows(captured)) {
            return Ok(());
        }
        self.stats.captured.add(1);

        // If the only reference is ours, the encoder is done with the texture
        // and it can be overwritten.
        let Some(target) = self.pool.iter().find(|t| Arc::strong_count(t) == 1).cloned() else {
            self.stats.dropped.add(1);
            return Ok(());
        };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        let source_size = (desc.Width, desc.Height);
        // The window or screen size may have changed on the fly. The video keeps its original
        // size, and the picture is fitted into it with black bars.
        if self.converter.as_ref().is_none_or(|(size, _)| *size != source_size) {
            let converter =
                Converter::new(&self.device, (source_size, d3d::RGB), (self.size, d3d::YUV))?;
            self.converter = Some((source_size, converter));
        }
        let (_, converter) =
            self.converter.as_ref().with_context(|| t!("no converter", "нет конвертера"))?;
        converter.blit(
            (source, 0, d3d::rect(source_size)),
            (&target, d3d::fit(source_size, self.size)),
        )?;

        self.messages.send(Message::Frame(Frame { texture: target, captured })).map_err(|_| {
            anyhow!(t!("the encoder thread has stopped", "поток кодировщика остановился"))
        })
    }
}

/// COM objects cannot move between threads by default, and the compiler enforces it.
/// `unsafe impl Send` means "I have checked it myself": asynchronous MFTs are made for this.
struct Shared<T>(T);
unsafe impl<T> Send for Shared<T> {}

impl<T> Shared<T> {
    fn into_inner(self) -> T {
        self.0
    }
}

fn encode_loop(
    device: ID3D11Device,
    activate: &IMFActivate,
    mut job: Job,
    messages: Sender<Message>,
    inbox: Receiver<Message>,
) -> Result<()> {
    let manager = d3d::device_manager(&device)?;
    let mut bitrate = job.bitrate.load(Relaxed);
    let encoder = create_encoder(activate, &manager, job.info, bitrate)?;
    let codec: ICodecAPI = encoder.cast()?;

    // The encoder itself tells when it needs a frame and when a result is ready.
    // A separate thread waits for these events and puts them into the same queue as frames.
    let events = Shared(encoder.cast::<IMFMediaEventGenerator>()?);
    std::thread::spawn(move || {
        let events = events.into_inner();
        loop {
            let event = unsafe { events.GetEvent(MF_EVENT_FLAG_NONE).and_then(|e| e.GetType()) };
            let message = match event {
                Ok(kind) if kind == METransformNeedInput.0 as u32 => Message::NeedInput,
                Ok(kind) if kind == METransformHaveOutput.0 as u32 => Message::HaveOutput,
                Ok(_) => continue,
                Err(error) => Message::Failed(error.into()),
            };
            let failed = matches!(message, Message::Failed(_));
            if messages.send(message).is_err() || failed {
                return;
            }
        }
    });

    unsafe {
        encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
    }

    let mut free_slots = 0;
    let mut pending: Option<Frame> = None;
    let mut in_flight: VecDeque<Frame> = VecDeque::new();
    let mut last: Option<Arc<ID3D11Texture2D>> = None;
    let mut seq = 0;

    loop {
        let message = match inbox.recv_timeout(IDLE) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => match &last {
                Some(texture) => {
                    Message::Frame(Frame { texture: texture.clone(), captured: now() })
                }
                None => continue,
            },
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        match message {
            Message::Failed(error) => {
                return Err(error
                    .context(t!("the encoder reported an error", "кодировщик сообщил об ошибке")));
            }
            Message::NeedInput => free_slots += 1,
            Message::Frame(frame) => {
                // The previous frame is not sent yet, and there is already a new one: the old one
                // is not needed, otherwise the delay would pile up.
                if pending.replace(frame).is_some() {
                    job.stats.dropped.add(1);
                }
            }
            Message::HaveOutput => {
                if let Some(data) = take_output(&encoder)? {
                    // There are no B-frames, so the output order is the same as the input order.
                    let frame = in_flight.pop_front().with_context(|| {
                        t!("unexpected frame from the encoder", "лишний кадр от кодировщика")
                    })?;
                    job.deliver(seq, frame.captured, data)?;
                    seq += 1;
                }
            }
        }

        if free_slots > 0
            && let Some(frame) = pending.take()
        {
            adjust(&codec, &job, &mut bitrate)?;
            let sample = wrap_texture(&frame, job.info.fps)?;
            unsafe { encoder.ProcessInput(0, &sample, 0)? };
            free_slots -= 1;
            last = Some(frame.texture.clone());
            in_flight.push_back(frame);
        }
    }
}

impl Job {
    /// Passes a compressed frame on.
    pub fn deliver(&mut self, seq: u64, captured: i64, data: Vec<u8>) -> Result<()> {
        self.stats.encoded.add(1);
        self.stats.bytes.add(data.len() as u64);
        let encoded = now();
        self.stats.encode_time.add((encoded - captured) as u64);
        (self.sink)(Packet {
            seq,
            key: self.info.codec.is_keyframe(&data),
            captured,
            encoded,
            received: encoded,
            data,
        })
    }
}

/// Carries out the orders from the network before the next frame.
/// `bitrate` is the one that the encoder works with now.
pub fn adjust(codec: &ICodecAPI, job: &Job, bitrate: &mut u32) -> Result<()> {
    // Small changes are skipped so as not to disturb the encoder for nothing.
    let wanted = job.bitrate.load(Relaxed);
    if wanted.abs_diff(*bitrate) > *bitrate / 50 {
        let value = wanted.into();
        if let Err(error) = unsafe { codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &value) } {
            println!(
                "{}",
                t!(
                    "Cannot change the bitrate on the fly: {error}",
                    "Битрейт на ходу не меняется: {error}"
                )
            );
        }
        *bitrate = wanted;
    }
    if job.keyframe.swap(false, Relaxed) {
        unsafe { codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into()) }.with_context(
            || {
                t!(
                    "the encoder cannot produce a keyframe on request",
                    "кодировщик не умеет делать ключевой кадр по запросу"
                )
            },
        )?;
    }
    Ok(())
}

/// Gives the texture to the encoder without copying it to ordinary memory.
fn wrap_texture(frame: &Frame, fps: u32) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &*frame.texture, 0, false)?;
        buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(frame.captured)?;
        sample.SetSampleDuration(10_000_000 / fps as i64)?;
        Ok(sample)
    }
}

fn take_output(encoder: &IMFTransform) -> Result<Option<Vec<u8>>> {
    let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
    let mut status = 0;
    unsafe {
        let result = encoder.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        ManuallyDrop::drop(&mut output[0].pEvents);
        match result {
            Ok(()) => Ok(Some(read_sample(&sample.with_context(|| {
                t!("the encoder returned an empty frame", "кодировщик вернул пустой кадр")
            })?)?)),
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let format = encoder.GetOutputAvailableType(0, 0)?;
                encoder.SetOutputType(0, &format, 0)?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }
}

pub fn read_sample(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut data, mut len) = (std::ptr::null_mut(), 0);
        buffer.Lock(&mut data, None, Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}

/// What Media Foundation calls this codec.
pub fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::H265 => MFVideoFormat_HEVC,
    }
}

/// Description of the video format, shared by the encoder and the decoder.
pub fn video_type(subtype: &GUID, info: VideoInfo) -> Result<IMFMediaType> {
    let pair = |a: u32, b: u32| ((a as u64) << 32) | b as u64;
    unsafe {
        let format = MFCreateMediaType()?;
        format.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        format.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        format.SetUINT64(&MF_MT_FRAME_SIZE, pair(info.size.0, info.size.1))?;
        format.SetUINT64(&MF_MT_FRAME_RATE, pair(info.fps, 1))?;
        format.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        format.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(format)
    }
}

fn create_encoder(
    activate: &IMFActivate,
    manager: &IMFDXGIDeviceManager,
    info: VideoInfo,
    bitrate: u32,
) -> Result<IMFTransform> {
    unsafe {
        let encoder: IMFTransform = activate.ActivateObject()?;
        let attributes = encoder.GetAttributes()?;
        attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
        encoder.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        configure(&encoder, info, bitrate)?;
        Ok(encoder)
    }
}

/// Settings and formats, the same for the GPU and the CPU.
pub fn configure(encoder: &IMFTransform, info: VideoInfo, bitrate: u32) -> Result<()> {
    unsafe {
        // Settings for minimal latency. What is supported depends on the GPU,
        // so a refusal is not fatal, but it is worth knowing about.
        let codec: ICodecAPI = encoder.cast()?;
        let set = |name: &str, key: &GUID, value: VARIANT| {
            if let Err(error) = codec.SetValue(key, &value) {
                println!(
                    "{}",
                    t!(
                        "  option \"{name}\" was rejected: {error}",
                        "  параметр «{name}» не принят: {error}"
                    )
                );
            }
        };
        let cbr = eAVEncCommonRateControlMode_CBR.0 as u32;
        set(
            tr("constant bitrate", "постоянный битрейт"),
            &CODECAPI_AVEncCommonRateControlMode,
            cbr.into(),
        );
        set(tr("bitrate", "битрейт"), &CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
        set(tr("low latency", "низкая задержка"), &CODECAPI_AVLowLatencyMode, true.into());
        // New viewers request a keyframe themselves, this interval is only a safety net.
        set(
            tr("keyframe every 5 s", "ключевой кадр раз в 5 с"),
            &CODECAPI_AVEncMPVGOPSize,
            (info.fps * 5).into(),
        );
        // B-frames wait for the following ones and add delay. NVIDIA does not know this option
        // and does not produce them anyway, so a refusal is normal here.
        let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &0u32.into());

        let output = video_type(&subtype(info.codec), info)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        let profile = match info.codec {
            Codec::H264 => eAVEncH264VProfile_High.0,
            Codec::H265 => eAVEncH265VProfile_Main_420_8.0,
        };
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
        encoder.SetOutputType(0, &output, 0).with_context(|| {
            let codec = info.codec;
            t!("the encoder rejected the {codec} format", "кодировщик не принял формат {codec}")
        })?;
        encoder
            .SetInputType(0, &video_type(&MFVideoFormat_NV12, info)?, 0)
            .with_context(|| t!("the encoder rejected NV12", "кодировщик не принял NV12"))?;
        Ok(())
    }
}

/// The encoder of the GPU and its name.
fn find_gpu_encoder(codec: Codec) -> Result<(IMFActivate, String)> {
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let formats = (MFVideoFormat_NV12, subtype(codec));
    let found = find_transforms(MFT_CATEGORY_VIDEO_ENCODER, flags, formats)?;
    found.into_iter().next().with_context(|| {
        t!("the GPU cannot encode {codec}", "видеокарта не умеет сжимать в {codec}")
    })
}

/// Reports in advance if the GPU cannot encode this, before anyone gets the link.
pub fn check_gpu(codec: Codec) -> Result<()> {
    find_gpu_encoder(codec).map(|_| ())
}

/// Encoders and decoders that Windows knows, the best ones first.
pub fn find_transforms(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    (input, output): (GUID, GUID),
) -> Result<Vec<(IMFActivate, String)>> {
    let kind =
        |subtype| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    unsafe {
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0;
        let (input, output) = (kind(input), kind(output));
        MFTEnumEx(category, flags, Some(&input), Some(&output), &mut list, &mut count)?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        // Take every element so that the extra ones are released, and then the array itself.
        let found: Vec<_> = (0..count as usize).filter_map(|i| list.add(i).read()).collect();
        CoTaskMemFree(Some(list as *const c_void));
        found
            .into_iter()
            .map(|activate| {
                let (mut text, mut len) = (PWSTR::null(), 0);
                activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut len)?;
                let name = text.to_string();
                CoTaskMemFree(Some(text.0 as *const c_void));
                Ok((activate, name?))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many frames per second are left from a source running at `source`.
    fn limited(source: i64, fps: u32) -> usize {
        let mut limiter = Limiter::new(fps);
        let start = 123_456_789;
        let frames = (0..source * 10).filter(|i| limiter.allows(start + i * 10_000_000 / source));
        frames.count() / 10
    }

    #[test]
    fn limiter_keeps_requested_rate() {
        assert_eq!(limited(100, 60), 60);
        assert_eq!(limited(144, 60), 60);
        assert_eq!(limited(240, 30), 30);
    }

    #[test]
    fn limiter_does_not_catch_up_after_pause() {
        let mut limiter = Limiter::new(50); // one frame per 200_000 units
        assert!(limiter.allows(1_000_000));
        // The screen did not change for a long time, and then frames came one after another.
        let burst = (0..100).filter(|i| limiter.allows(900_000_000 + i * 10_000)).count();
        assert!(burst <= 7, "too many frames let through at once: {burst}");
    }
}
