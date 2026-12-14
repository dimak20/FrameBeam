//! The same as encoder.rs, but on the CPU: the H.264 encoder that is built into Windows.

use std::mem::ManuallyDrop;
use std::sync::mpsc::{Receiver, RecvTimeoutError};

use anyhow::{Context, Result, ensure};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::Interface;

use crate::d3d;
use crate::encoder::{self, Frame, IDLE, Job, Message};
use crate::lang::t;
use crate::protocol::{VideoInfo, now};

/// It refuses to work with a higher frame rate, whatever the picture size.
pub const MAX_FPS: u32 = 172;

/// Unlike the GPU, this encoder works at once: it takes a frame and gives the result back.
pub fn run(device: &ID3D11Device, mut job: Job, inbox: &Receiver<Message>) -> Result<()> {
    let name = t!("Windows H.264 on the CPU", "Windows H.264 на процессоре");
    println!("{}", t!("Encoder: {name}", "Кодировщик: {name}"));
    let mut bitrate = job.bitrate.load(std::sync::atomic::Ordering::Relaxed);
    let encoder = create(job.info, bitrate)?;
    let codec: ICodecAPI = encoder.cast()?;
    let reader = Reader::new(device, job.info)?;

    let mut last: Option<Frame> = None;
    let mut seq = 0;
    loop {
        match inbox.recv_timeout(IDLE) {
            Ok(Message::Frame(frame)) => last = Some(frame),
            // The other messages come only from the GPU.
            Ok(_) => continue,
            // The screen does not change: repeat the last frame, as the GPU encoder does.
            Err(RecvTimeoutError::Timeout) => match &mut last {
                Some(frame) => frame.captured = now(),
                None => continue,
            },
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        // The CPU may be slower than the screen. Only the newest frame matters.
        while let Ok(message) = inbox.try_recv() {
            if let Message::Frame(frame) = message {
                last = Some(frame);
                job.stats.dropped.add(1);
            }
        }
        let Some(frame) = &last else { continue };

        encoder::adjust(&codec, &job, &mut bitrate)?;
        let sample = reader.read(frame, job.info.fps)?;
        unsafe { encoder.ProcessInput(0, &sample, 0)? };
        let captured = frame.captured;
        if let Some(data) = take_output(&encoder)? {
            job.deliver(seq, captured, data)?;
            seq += 1;
        }
    }
}

fn create(info: VideoInfo, bitrate: u32) -> Result<IMFTransform> {
    let found = encoder::find_transforms(
        MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        (MFVideoFormat_NV12, encoder::subtype(info.codec)),
    )?;
    let (activate, _) = found
        .first()
        .with_context(|| t!("Windows has no H.264 encoder", "в Windows нет кодировщика H.264"))?;
    unsafe {
        let encoder: IMFTransform = activate.ActivateObject()?;
        encoder::configure(&encoder, info, bitrate)?;
        encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok(encoder)
    }
}

/// In the low latency mode every frame comes out right after it went in.
fn take_output(encoder: &IMFTransform) -> Result<Option<Vec<u8>>> {
    unsafe {
        // Here the memory for the result is ours, the encoder tells how much it needs.
        let size = encoder.GetOutputStreamInfo(0)?.cbSize.max(1024 * 1024);
        let sample = MFCreateSample()?;
        sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(Some(sample)),
            ..Default::default()
        }];
        let mut status = 0;
        let result = encoder.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        ManuallyDrop::drop(&mut output[0].pEvents);
        match result {
            Ok(()) => sample.map(|sample| encoder::read_sample(&sample)).transpose(),
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(error) => Err(error).with_context(|| {
                t!("the encoder reported an error", "кодировщик сообщил об ошибке")
            }),
        }
    }
}

/// Copies frames from video memory to ordinary memory.
struct Reader {
    context: ID3D11DeviceContext,
    readable: ID3D11Texture2D,
    size: (usize, usize),
}

impl Reader {
    fn new(device: &ID3D11Device, info: VideoInfo) -> Result<Self> {
        Ok(Self {
            context: unsafe { device.GetImmediateContext()? },
            readable: d3d::create_readable(device, info.size, DXGI_FORMAT_NV12)?,
            size: (info.size.0 as usize, info.size.1 as usize),
        })
    }

    fn read(&self, frame: &Frame, fps: u32) -> Result<IMFSample> {
        let (width, height) = self.size;
        // NV12: all the brightness, then half as many rows with colour.
        let rows = height + height / 2;
        unsafe {
            let buffer = MFCreateMemoryBuffer((width * rows) as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;

            self.context.CopyResource(&self.readable, &*frame.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&self.readable, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            ensure!(pitch >= width, "row of {pitch} bytes is shorter than {width}");
            for row in 0..rows {
                // Rows in video memory may be longer than the picture.
                let source = mapped.pData.cast::<u8>().add(row * pitch);
                target.add(row * width).copy_from_nonoverlapping(source, width);
            }
            self.context.Unmap(&self.readable, 0);

            buffer.Unlock()?;
            buffer.SetCurrentLength((width * rows) as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(frame.captured)?;
            sample.SetSampleDuration(10_000_000 / fps as i64)?;
            Ok(sample)
        }
    }
}
