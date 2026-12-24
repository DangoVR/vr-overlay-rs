use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1};
use windows::core::{Error, Result as WinResult, s};

/// Create a D3D11 device and immediate context on the OpenVR output adapter.
pub fn create_d3d11_device(
    adapter_index: u32,
) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    // SAFETY: The factory returns an owned adapter reference for the requested index.
    let adapter = unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("create DXGI factory: {e}"))?;
        factory
            .EnumAdapters(adapter_index)
            .map_err(|e| format!("open SteamVR adapter {adapter_index}: {e}"))?
    };
    device_on(Some(&adapter))
        .map_err(|e| format!("create D3D11 device on adapter {adapter_index}: {e}"))
}

fn device_on(
    adapter: Option<&IDXGIAdapter>,
) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let driver = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_WARP
    };
    let mut device = None;
    let mut context = None;
    // SAFETY: An explicit adapter requires UNKNOWN; WARP requires a null adapter.
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|e| e.to_string())?;
    Ok((
        device.ok_or("D3D11 returned no device")?,
        context.ok_or("D3D11 returned no immediate context")?,
    ))
}

/// Minimum ring depth so textures submitted to OpenVR are not overwritten while
/// the compositor is asynchronously reading recent frames.
const MIN_RING_FRAMES: usize = 4;

/// Reusable D3D11 RGBA8 texture uploader with a ring buffer so textures retained
/// by active OpenVR overlay handles are never overwritten while in flight.
pub struct D3d11Uploader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    desc: D3D11_TEXTURE2D_DESC,
    bytes: usize,
    frames: Vec<ID3D11Texture2D>,
    cursor: usize,
}

fn rgba_byte_len([width, height]: [u32; 2]) -> Result<usize, String> {
    let bytes = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("D3D11 RGBA texture size overflow")?;
    if bytes == 0 || bytes as usize > isize::MAX as usize {
        return Err("invalid D3D11 RGBA texture dimensions".into());
    }
    Ok(bytes as usize)
}

fn rgba_texture_desc([width, height]: [u32; 2]) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    }
}

impl D3d11Uploader {
    /// Create a texture uploader bound to an existing D3D11 device and immediate context.
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        pixels: [u32; 2],
    ) -> Result<Self, String> {
        let bytes = rgba_byte_len(pixels)?;
        Ok(Self {
            device,
            context,
            desc: rgba_texture_desc(pixels),
            bytes,
            frames: Vec::with_capacity(MIN_RING_FRAMES),
            cursor: 0,
        })
    }

    /// Create a D3D11 device on the requested SteamVR DXGI adapter and build an uploader.
    pub fn for_adapter(adapter_index: u32, pixels: [u32; 2]) -> Result<Self, String> {
        let (device, context) = create_d3d11_device(adapter_index)?;
        Self::new(device, context, pixels)
    }

    /// Create an independent texture-pool uploader sharing this D3D11 device and immediate context.
    pub fn clone_for_pixels(&self, pixels: [u32; 2]) -> Result<Self, String> {
        Self::new(self.device.clone(), self.context.clone(), pixels)
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    pub fn pixels(&self) -> [u32; 2] {
        [self.desc.Width, self.desc.Height]
    }

    /// Reconfigure the target dimensions, discarding previously pooled textures if changed.
    pub fn resize(&mut self, pixels: [u32; 2]) -> Result<(), String> {
        if pixels == self.pixels() {
            return Ok(());
        }
        let bytes = rgba_byte_len(pixels)?;
        self.desc = rgba_texture_desc(pixels);
        self.bytes = bytes;
        self.frames.clear();
        self.cursor = 0;
        Ok(())
    }

    /// Upload one tightly packed RGBA8 frame without overwriting any texture in `retained`.
    pub fn upload_rgba(
        &mut self,
        rgba: &[u8],
        retained: &[&ID3D11Texture2D],
    ) -> Result<ID3D11Texture2D, String> {
        if rgba.len() != self.bytes {
            return Err(format!(
                "expected {} RGBA bytes, got {}",
                self.bytes,
                rgba.len()
            ));
        }
        let min_frames = retained.len().saturating_add(1).max(MIN_RING_FRAMES);
        let len = self.frames.len();
        let chosen = if len < min_frames {
            None
        } else {
            (0..len).find_map(|offset| {
                let idx = (self.cursor + offset) % len;
                let candidate = &self.frames[idx];
                (!retained.contains(&candidate)).then_some(idx)
            })
        };
        let index = match chosen {
            Some(idx) => idx,
            None => {
                let mut created = None;
                // SAFETY: The descriptor and output slot remain live for CreateTexture2D.
                unsafe {
                    self.device
                        .CreateTexture2D(&self.desc, None, Some(&mut created))
                }
                .map_err(|e| format!("create OpenVR RGBA texture: {e}"))?;
                let texture = created.ok_or("D3D11 returned no RGBA texture")?;
                self.frames.push(texture);
                self.frames.len() - 1
            }
        };
        let texture = self.frames[index].clone();
        self.cursor = (index + 1) % self.frames.len();
        // SAFETY: `rgba.len() == self.desc.Width * self.desc.Height * 4` was validated above.
        unsafe {
            self.context.UpdateSubresource(
                &texture,
                0,
                None,
                rgba.as_ptr().cast(),
                self.desc.Width * 4,
                0,
            );
            self.context.Flush();
        }
        Ok(texture)
    }

    pub(super) fn in_use<'a>(
        &self,
        submitted: impl IntoIterator<Item = &'a ID3D11Texture2D>,
    ) -> bool {
        submitted
            .into_iter()
            .any(|frame| self.frames.contains(frame))
    }

    /// Convenience upload for a single overlay retaining its previously submitted texture.
    pub fn upload_rgba_single(
        &mut self,
        rgba: &[u8],
        current: Option<&ID3D11Texture2D>,
    ) -> Result<ID3D11Texture2D, String> {
        match current {
            Some(tex) => self.upload_rgba(rgba, &[tex]),
            None => self.upload_rgba(rgba, &[]),
        }
    }
}

/// WGC supplies BGRA; a typed shader read converts the channel order and discards window alpha.
pub struct D3d11Mirror {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    shader: ID3D11ComputeShader,
    targets: Option<MirrorTargets>,
}

const MIRROR_RING_SLOTS: usize = 4;

struct MirrorTargets {
    pixels: [u32; 2],
    crop: ID3D11Texture2D,
    input: ID3D11ShaderResourceView,
    outputs: [(ID3D11Texture2D, ID3D11UnorderedAccessView); MIRROR_RING_SLOTS],
    cursor: usize,
}

impl MirrorTargets {
    fn new(device: &ID3D11Device, pixels: [u32; 2]) -> WinResult<Self> {
        let desc = rgba_texture_desc(pixels);
        let crop_desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ..desc
        };
        let output_desc = D3D11_TEXTURE2D_DESC {
            BindFlags: desc.BindFlags | D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            ..desc
        };
        let output = || {
            let mut texture = None;
            let mut view = None;
            // SAFETY: The typed RGBA texture has UAV binding and a single mip level.
            unsafe {
                device.CreateTexture2D(&output_desc, None, Some(&mut texture))?;
                let texture = texture.ok_or(E_POINTER)?;
                device.CreateUnorderedAccessView(&texture, None, Some(&mut view))?;
                Ok::<_, Error>((texture, view.ok_or(E_POINTER)?))
            }
        };
        let mut crop = None;
        let mut input = None;
        // SAFETY: The default view covers the single BGRA mip of the cropped frame.
        unsafe {
            device.CreateTexture2D(&crop_desc, None, Some(&mut crop))?;
            let crop = crop.ok_or(E_POINTER)?;
            device.CreateShaderResourceView(&crop, None, Some(&mut input))?;
            Ok(Self {
                pixels,
                crop,
                input: input.ok_or(E_POINTER)?,
                outputs: [output()?, output()?, output()?, output()?],
                cursor: 0,
            })
        }
    }
}

impl D3d11Mirror {
    pub fn new(uploader: &D3d11Uploader) -> WinResult<Self> {
        const SOURCE: &[u8] = br"
            Texture2D<float4> image : register(t0);
            RWTexture2D<unorm float4> outputImage : register(u0);
            [numthreads(8, 8, 1)]
            void main(uint3 id : SV_DispatchThreadID) {
                uint w, h;
                image.GetDimensions(w, h);
                if (id.x < w && id.y < h)
                    outputImage[id.xy] = float4(image.Load(int3(id.xy, 0)).rgb, 1.0);
            }
        ";
        let mut code = None;
        let mut shader = None;
        // SAFETY: Source is static and the compiled blob owns its bytes through shader creation.
        unsafe {
            D3DCompile(
                SOURCE.as_ptr().cast(),
                SOURCE.len(),
                None,
                None,
                None,
                s!("main"),
                s!("cs_5_0"),
                0,
                0,
                &mut code,
                None,
            )?;
            let code = code.ok_or(E_POINTER)?;
            let bytes =
                std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize());
            uploader
                .device
                .CreateComputeShader(bytes, None, Some(&mut shader))?;
        }
        Ok(Self {
            device: uploader.device.clone(),
            context: uploader.context.clone(),
            shader: shader.ok_or(E_POINTER)?,
            targets: None,
        })
    }

    pub fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        region: &D3D11_BOX,
        retained: Option<&ID3D11Texture2D>,
    ) -> WinResult<ID3D11Texture2D> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `source` is live and `desc` is writable.
        let device = unsafe {
            source.GetDesc(&mut desc);
            source.GetDevice()?
        };
        if device != self.device
            || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.SampleDesc.Count != 1
            || region.front != 0
            || region.back != 1
            || region.left >= region.right
            || region.top >= region.bottom
            || region.right > desc.Width
            || region.bottom > desc.Height
        {
            return Err(E_INVALIDARG.into());
        }
        let pixels = [region.right - region.left, region.bottom - region.top];
        let targets = match &mut self.targets {
            Some(targets) if targets.pixels == pixels => targets,
            _ => self
                .targets
                .insert(MirrorTargets::new(&self.device, pixels)?),
        };
        let slot = (0..targets.outputs.len())
            .map(|offset| (targets.cursor + offset) % targets.outputs.len())
            .find(|&idx| retained != Some(&targets.outputs[idx].0))
            .unwrap_or(targets.cursor);
        targets.cursor = (slot + 1) % targets.outputs.len();
        let (texture, output) = &targets.outputs[slot];
        let context = &self.context;
        // SAFETY: The checked box fits both textures. Unbind views before OpenVR takes the frame.
        unsafe {
            context.CopySubresourceRegion(&targets.crop, 0, 0, 0, 0, source, 0, Some(region));
            context.CSSetShader(&self.shader, None);
            context.CSSetShaderResources(0, Some(&[Some(targets.input.clone())]));
            context.CSSetUnorderedAccessViews(0, 1, Some(&Some(output.clone())), None);
            context.Dispatch(pixels[0].div_ceil(8), pixels[1].div_ceil(8), 1);
            context.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            context.CSSetShaderResources(0, Some(&[None]));
            context.CSSetShader(None, None);
            context.Flush();
        }
        Ok(texture.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readback(uploader: &D3d11Uploader, texture: &ID3D11Texture2D) -> [u8; 24] {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: The output descriptor is writable for the duration of GetDesc.
        unsafe { texture.GetDesc(&mut desc) };
        assert_eq!(desc.Format, DXGI_FORMAT_R8G8B8A8_UNORM);
        assert_eq!([desc.Width, desc.Height], [3, 2]);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging = None;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let mut bytes = [0; 24];
        // SAFETY: Staging matches the source. Copy only the active bytes before Unmap.
        unsafe {
            uploader
                .device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            uploader.context.CopyResource(&staging, texture);
            uploader
                .context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            for (y, row) in bytes.as_chunks_mut::<12>().0.iter_mut().enumerate() {
                let start = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                row.copy_from_slice(std::slice::from_raw_parts(start, 12));
            }
            uploader.context.Unmap(&staging, 0);
        }
        bytes
    }

    #[test]
    fn mirror_crops_bgra_to_opaque_rgba_without_replacing_the_submitted_frame() {
        let (device, context) = device_on(None).unwrap();
        let up = D3d11Uploader::new(device, context, [3, 2]).unwrap();
        let mut mirror = D3d11Mirror::new(&up).unwrap();
        let desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ..rgba_texture_desc([4, 3])
        };
        let mut pixels = [0u8; 48];
        pixels[20..24].copy_from_slice(&[12, 34, 56, 0]);
        pixels[44..48].copy_from_slice(&[78, 90, 123, 17]);
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: 16,
            SysMemSlicePitch: 0,
        };
        let mut source = None;
        // SAFETY: Three 16-byte BGRA rows cover the entire source.
        unsafe {
            up.device()
                .CreateTexture2D(&desc, Some(&data), Some(&mut source))
                .unwrap();
        }
        let source = source.unwrap();
        let region = D3D11_BOX {
            left: 1,
            top: 1,
            right: 4,
            bottom: 3,
            front: 0,
            back: 1,
        };
        let first = mirror.convert(&source, &region, None).unwrap();
        let shifted = D3D11_BOX {
            left: 0,
            right: 3,
            ..region
        };
        let second = mirror.convert(&source, &shifted, Some(&first)).unwrap();
        let third = mirror.convert(&source, &region, Some(&second)).unwrap();
        let fourth = mirror.convert(&source, &shifted, Some(&third)).unwrap();
        assert_ne!(first, second);
        assert_ne!(first, third);
        assert_ne!(first, fourth);
        assert_ne!(second, third);
        assert_ne!(second, fourth);
        assert_ne!(third, fourth);
        let bytes = readback(&up, &second);
        assert_eq!(bytes[..8], [0, 0, 0, 255, 56, 34, 12, 255]);
        let old = readback(&up, &first);
        assert_eq!(old[..4], [56, 34, 12, 255]);
        assert_eq!(old[20..], [123, 90, 78, 255]);
        let invalid = D3D11_BOX { right: 5, ..region };
        assert_eq!(
            mirror.convert(&source, &invalid, None).unwrap_err().code(),
            E_INVALIDARG
        );

        let (device, context) = device_on(None).unwrap();
        let other = D3d11Uploader::new(device, context, [3, 2]).unwrap();
        let mut foreign = D3d11Mirror::new(&other).unwrap();
        assert_eq!(
            foreign.convert(&source, &region, None).unwrap_err().code(),
            E_INVALIDARG
        );
    }

    #[test]
    fn rgba_round_trip_keeps_both_submitted_images_intact() {
        let (device, context) = create_d3d11_device(0).or_else(|_| device_on(None)).unwrap();
        let mut uploader = D3d11Uploader::new(device, context, [3, 2]).unwrap();
        let mut pixels = [
            0, 0, 0, 0, 64, 12, 3, 96, 0, 0, 255, 255, 9, 2, 5, 17, 0, 255, 0, 255, 250, 50, 100,
            255,
        ];
        let tab = uploader.upload_rgba(&pixels, &[]).unwrap();
        let original = pixels;
        let mut recent: Vec<(ID3D11Texture2D, [u8; 24])> = Vec::new();
        for red in 1..=8 {
            pixels[4] = red;
            let mut retained: Vec<&ID3D11Texture2D> = vec![&tab];
            if let Some((last, _)) = recent.last() {
                retained.push(last);
            }
            let next = uploader.upload_rgba(&pixels, &retained).unwrap();
            assert_eq!(readback(&uploader, &next), pixels);
            for (older, expected) in recent.iter().rev().take(2) {
                assert_ne!(older, &next);
                assert_eq!(readback(&uploader, older), *expected);
            }
            recent.push((next, pixels));
        }
        assert_eq!(readback(&uploader, &tab), original);
        assert!(uploader.in_use([&tab]));
        assert!(uploader.in_use([&recent.last().unwrap().0]));
        let mut other = uploader.clone_for_pixels([3, 2]).unwrap();
        let mirror = other.upload_rgba(&pixels, &[]).unwrap();
        assert!(!uploader.in_use([&mirror]));
    }
}
