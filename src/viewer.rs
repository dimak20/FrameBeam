//! The viewer side: H.264 or H.265 -> NV12 texture -> window.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{BOOL, Interface};

use crate::d3d::{self, Converter};
use crate::encoder::{find_transforms, subtype, video_type};
use crate::lang::t;
use crate::protocol::{Codec, Packet, VideoInfo};
use crate::stats::Stats;
use crate::window::{Target, WindowSize};

/// How often to check whether the window has changed its size under a still picture.
const REFRESH: Duration = Duration::from_millis(15);

pub fn view_loop(
    target: Target,
    info: VideoInfo,
    packets: Receiver<Packet>,
    stats: Arc<Stats>,
) -> Result<()> {
    // Its own device, separate from the streamer: normally this is another PC.
    let device = d3d::create_device()?;
    let decoder = Decoder::new(&device, info)?;
    let mut screen = Screen::new(&device, target, info)?;

    loop {
        match packets.recv_timeout(REFRESH) {
            Ok(packet) => decoder.decode(&packet, |texture, layer| {
                screen.frame = Some((texture.clone(), layer));
                if screen.show()? {
                    stats.frame_shown(&packet);
                }
                Ok(())
            })?,
            // Windows captures only changes, so a still picture may bring no frames for a long time.
            Err(RecvTimeoutError::Timeout) => screen.refresh()?,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// Windows always has a decoder for H.264. For H.265 it comes as a separate extension.
pub fn find_decoder(codec: Codec) -> Result<IMFActivate> {
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let formats = (subtype(codec), MFVideoFormat_NV12);
    let found = find_transforms(MFT_CATEGORY_VIDEO_DECODER, flags, formats)?;
    found.into_iter().next().map(|(decoder, _)| decoder).with_context(|| match codec {
        Codec::H264 => t!("Windows has no H.264 decoder", "в Windows нет декодера H.264"),
        Codec::H265 => t!(
            "this computer cannot play H.265. Install \"HEVC Video Extensions\" from the Microsoft Store or ask the streamer to choose H.264",
            "на этом компьютере нечем показать H.265. Установи «Расширения для видео HEVC» из Microsoft Store или попроси стримера выбрать H.264"
        ),
    })
}

struct Decoder {
    transform: IMFTransform,
    /// Must live as long as the decoder. The underscore tells the compiler
    /// that the field is intentionally never read.
    _manager: IMFDXGIDeviceManager,
}

impl Decoder {
    fn new(device: &ID3D11Device, info: VideoInfo) -> Result<Self> {
        let manager = d3d::device_manager(device)?;
        unsafe {
            let transform: IMFTransform = find_decoder(info.codec)?.ActivateObject()?;
            // Without this the decoder hoards frames "in reserve" and adds delay.
            transform.GetAttributes()?.SetUINT32(&MF_LOW_LATENCY, 1)?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .with_context(|| {
                    t!("the decoder rejected the GPU", "декодер не принял видеокарту")
                })?;
            transform.SetInputType(0, &video_type(&subtype(info.codec), info)?, 0)?;
            let decoder = Self { transform, _manager: manager };
            decoder.choose_output()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&self) -> Result<()> {
        for index in 0.. {
            unsafe {
                let format =
                    self.transform.GetOutputAvailableType(0, index).with_context(|| {
                        t!("the decoder cannot output NV12", "декодер не умеет отдавать NV12")
                    })?;
                if format.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.transform.SetOutputType(0, &format, 0)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Calls `on_frame` for every ready frame.
    fn decode(
        &self,
        packet: &Packet,
        mut on_frame: impl FnMut(&ID3D11Texture2D, u32) -> Result<()>,
    ) -> Result<()> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(packet.data.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            target.copy_from_nonoverlapping(packet.data.as_ptr(), packet.data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(packet.data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(packet.captured)?;
            self.transform.ProcessInput(0, &sample, 0)?;

            loop {
                let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut output, &mut status);
                let sample = ManuallyDrop::take(&mut output[0].pSample);
                ManuallyDrop::drop(&mut output[0].pEvents);
                match result {
                    Ok(()) => {
                        let sample = sample.with_context(|| {
                            t!("the decoder returned an empty frame", "декодер вернул пустой кадр")
                        })?;
                        let buffer: IMFDXGIBuffer =
                            sample.GetBufferByIndex(0)?.cast().with_context(|| {
                                t!(
                                    "the decoder runs on the CPU instead of the GPU",
                                    "декодер работает на процессоре, а не на видеокарте"
                                )
                            })?;
                        let mut texture: Option<ID3D11Texture2D> = None;
                        buffer.GetResource(
                            &ID3D11Texture2D::IID,
                            &mut texture as *mut _ as *mut *mut c_void,
                        )?;
                        let texture = texture.with_context(|| {
                            t!("the frame has no texture", "в кадре нет текстуры")
                        })?;
                        on_frame(&texture, buffer.GetSubresourceIndex()?)?;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.choose_output()?,
                    Err(e) => {
                        return Err(e).with_context(|| {
                            t!(
                                "the decoder could not parse a frame",
                                "декодер не смог разобрать кадр"
                            )
                        });
                    }
                }
            }
        }
    }
}

struct Screen {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    flags: DXGI_SWAP_CHAIN_FLAG,
    present: DXGI_PRESENT,
    converter: Converter,
    gpu_done: ID3D11Query,
    /// The last frame, for redrawing it: the texture of the decoder and the layer in it.
    /// The decoder will not write over it until it gets the next packet. A copy of every frame
    /// would be safer, but on an idle GPU it takes so long that the picture falls behind.
    frame: Option<(ID3D11Texture2D, u32)>,
    video: (u32, u32),
    size: (u32, u32),
    wanted: Arc<WindowSize>,
}

impl Screen {
    fn new(device: &ID3D11Device, target: Target, info: VideoInfo) -> Result<Self> {
        let window = HWND(target.window as *mut c_void);
        let wanted = target.size;
        // The window may have been minimized before the video started, and a zero size is not allowed.
        let size = (wanted.get().0.max(1), wanted.get().1.max(1));
        unsafe {
            let factory: IDXGIFactory5 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;

            // With tearing the frame goes out at once without waiting for the monitor refresh.
            let mut tearing = BOOL(0);
            let _ = factory.CheckFeatureSupport(
                DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                &mut tearing as *mut _ as *mut c_void,
                size_of::<BOOL>() as u32,
            );
            let (flags, present) = if tearing.as_bool() {
                (DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (DXGI_SWAP_CHAIN_FLAG(0), DXGI_PRESENT(0))
            };

            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: flags.0 as u32,
                ..Default::default()
            };
            let swap_chain = factory.CreateSwapChainForHwnd(device, window, &desc, None, None)?;
            factory.MakeWindowAssociation(window, DXGI_MWA_NO_WINDOW_CHANGES)?;

            let mut gpu_done = None;
            let query = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            device.CreateQuery(&query, Some(&mut gpu_done))?;

            Ok(Self {
                frame: None,
                device: device.clone(),
                context: device.GetImmediateContext()?,
                swap_chain,
                flags,
                present,
                converter: Converter::new(device, (info.size, d3d::YUV), (size, d3d::RGB))?,
                gpu_done: gpu_done.with_context(|| {
                    t!("failed to create a GPU query", "не создался запрос к видеокарте")
                })?,
                video: info.size,
                size,
                wanted,
            })
        }
    }

    /// Redraws the last frame if the window has changed its size.
    fn refresh(&mut self) -> Result<()> {
        if self.wanted.get() != self.size {
            self.show()?;
        }
        Ok(())
    }

    /// Returns false if there is nothing to show or nowhere (the window is minimized).
    fn show(&mut self) -> Result<bool> {
        let Some((frame, layer)) = self.frame.clone() else { return Ok(false) };
        let wanted = self.wanted.get();
        if wanted.0 == 0 || wanted.1 == 0 {
            return Ok(false);
        }
        unsafe {
            if wanted != self.size {
                self.swap_chain.ResizeBuffers(
                    0,
                    wanted.0,
                    wanted.1,
                    DXGI_FORMAT_UNKNOWN,
                    self.flags,
                )?;
                self.converter =
                    Converter::new(&self.device, (self.video, d3d::YUV), (wanted, d3d::RGB))?;
                self.size = wanted;
            }
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            // The decoder texture is slightly larger than the video (1088 rows, not 1080), take our part.
            let (from, to) = (d3d::rect(self.video), d3d::fit(self.video, self.size));
            self.converter.blit((&frame, layer, from), (&back, to))?;

            // The GPU runs commands asynchronously. We wait for it, otherwise the measurement
            // would show when the commands were sent, not when the frame was ready.
            self.context.End(&self.gpu_done);
            self.context.Flush();
            while !self.gpu_finished()? {
                std::thread::yield_now();
            }
            self.swap_chain.Present(0, self.present).ok()?;
        }
        Ok(true)
    }

    fn gpu_finished(&self) -> Result<bool> {
        let mut done = BOOL(0);
        unsafe {
            self.context.GetData(
                &self.gpu_done,
                Some(&mut done as *mut _ as *mut c_void),
                size_of::<BOOL>() as u32,
                0,
            )?;
        }
        Ok(done.as_bool())
    }
}
