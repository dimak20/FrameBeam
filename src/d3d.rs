//! Shared GPU helpers: the device, textures and the colour converter.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::core::Interface;

use crate::lang::t;

pub fn create_device() -> Result<ID3D11Device> {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    device.with_context(|| {
        t!("the GPU did not create a D3D11 device", "видеокарта не создала D3D11-устройство")
    })
}

/// Media Foundation uses the GPU from its own threads,
/// so the device needs its built-in lock.
pub fn device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    unsafe {
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager =
            manager.with_context(|| t!("no device manager", "нет менеджера устройств"))?;
        manager.ResetDevice(device, token)?;
        Ok(manager)
    }
}

pub fn create_texture(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.with_context(|| t!("failed to create a texture", "текстура не создалась"))
}

/// A texture in memory that the CPU can read. The GPU can only copy into it.
pub fn create_readable(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.with_context(|| t!("failed to create a texture", "текстура не создалась"))
}

pub const RGB: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
pub const YUV: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;

/// Converts colour and size on the GPU. The screen is stored as BGRA, while video codecs
/// understand NV12 (separate brightness, colour at half resolution).
pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Converter {
    pub fn new(
        device: &ID3D11Device,
        (input, input_color): ((u32, u32), DXGI_COLOR_SPACE_TYPE),
        (output, output_color): ((u32, u32), DXGI_COLOR_SPACE_TYPE),
    ) -> Result<Self> {
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let context: ID3D11VideoContext1 = device.GetImmediateContext()?.cast()?;
            let device: ID3D11VideoDevice = device.cast()?;
            let enumerator = device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = device.CreateVideoProcessor(&enumerator, 0)?;
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, input_color);
            context.VideoProcessorSetOutputColorSpace1(&processor, output_color);
            // The driver must not "enhance" the picture on its own.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            Ok(Self { device, context, enumerator, processor })
        }
    }

    /// Draws `from` (a part of `src`, layer `layer`) into the rectangle `to` of `dst`.
    pub fn blit(
        &self,
        (src, layer, from): (&ID3D11Texture2D, u32, RECT),
        (dst, to): (&ID3D11Texture2D, RECT),
    ) -> Result<()> {
        unsafe {
            let mut input = None;
            self.device.CreateVideoProcessorInputView(
                src,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: layer },
                    },
                },
                Some(&mut input),
            )?;
            let mut output = None;
            self.device.CreateVideoProcessorOutputView(
                dst,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut output),
            )?;
            let output = output.with_context(|| {
                t!("failed to open a texture for writing", "не удалось открыть текстуру для записи")
            })?;

            self.context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&from));
            self.context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&to));

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let result = self.context.VideoProcessorBlt(
                &self.processor,
                &output,
                0,
                std::slice::from_ref(&stream),
            );
            // The structure comes from C and will not release the reference by itself.
            ManuallyDrop::drop(&mut stream.pInputSurface);
            Ok(result?)
        }
    }
}

pub fn rect((width, height): (u32, u32)) -> RECT {
    RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 }
}

/// Fits a picture into a rectangle of another size, keeping the proportions.
pub fn fit(picture: (u32, u32), area: (u32, u32)) -> RECT {
    let scale = (area.0 as f64 / picture.0 as f64).min(area.1 as f64 / picture.1 as f64);
    let width = (picture.0 as f64 * scale).round() as i32;
    let height = (picture.1 as f64 * scale).round() as i32;
    let left = (area.0 as i32 - width) / 2;
    let top = (area.1 as i32 - height) / 2;
    RECT { left, top, right: left + width, bottom: top + height }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_ratio() {
        let r = fit((1920, 1080), (1920, 1080));
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1920, 1080));
        let r = fit((1920, 1080), (960, 1000));
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 230, 960, 770));
    }
}
