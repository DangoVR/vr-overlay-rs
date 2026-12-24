use ::windows::Win32::Foundation::{E_POINTER, HANDLE};
use ::windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use ::windows::Win32::Graphics::Direct2D::*;
use ::windows::Win32::Graphics::Direct3D11::*;
use ::windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use ::windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use ::windows::core::{Interface, Result as WinResult};
use nsh_engine::shader::SharedTexture;
use tiny_skia::{IntRect, Pixmap};

const MIN_OUTPUT_RING: usize = 4;

pub(super) struct Compositor {
    device: ID3D11Device5,
    context: ID3D11DeviceContext4,
    dc: ID2D1DeviceContext,
    size: D2D_SIZE_U,
    back: ID2D1Bitmap1,
    front: ID2D1Bitmap1,
    rings: [(f32, ID2D1SolidColorBrush); 2],
    imported: Option<Imported>,
    outputs: Vec<Output>,
    displayed: [Option<usize>; 2],
    cursor: usize,
}

struct Output {
    texture: ID3D11Texture2D,
    target: ID2D1Bitmap1,
}

struct Imported {
    set: u64,
    fence: ID3D11Fence,
    bitmaps: Vec<(usize, ID2D1Bitmap1)>,
}

fn properties(format: DXGI_FORMAT, options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        ..Default::default()
    }
}

fn surface_bitmap(
    dc: &ID2D1DeviceContext,
    texture: &ID3D11Texture2D,
    options: D2D1_BITMAP_OPTIONS,
) -> WinResult<ID2D1Bitmap1> {
    let surface: IDXGISurface = texture.cast()?;
    let props = properties(DXGI_FORMAT_B8G8R8A8_UNORM, options);
    // SAFETY: Both imported and output surfaces belong to the context's DXGI device.
    unsafe { dc.CreateBitmapFromDxgiSurface(&surface, Some(&props)) }
}

fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
) -> WinResult<ID3D11Texture2D> {
    let mut texture = None;
    // SAFETY: The descriptor and output storage live through the call.
    unsafe { device.CreateTexture2D(desc, None, Some(&mut texture)) }?;
    texture.ok_or_else(|| E_POINTER.into())
}

impl Output {
    fn new(device: &ID3D11Device, dc: &ID2D1DeviceContext, size: D2D_SIZE_U) -> WinResult<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.width,
            Height: size.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..Default::default()
        };
        let texture = create_texture(device, &desc)?;
        let target = surface_bitmap(dc, &texture, D2D1_BITMAP_OPTIONS_TARGET)?;
        Ok(Self { texture, target })
    }
}

impl Imported {
    fn new(device: &ID3D11Device5, shared: SharedTexture) -> WinResult<Self> {
        let mut fence = None;
        // SAFETY: NSH owns the live NT handle for this set. Only the COM reference is ours.
        unsafe { device.OpenSharedFence(HANDLE(shared.fence), &mut fence) }?;
        Ok(Self {
            set: shared.set,
            fence: fence.ok_or(E_POINTER)?,
            bitmaps: Vec::with_capacity(3),
        })
    }

    fn bitmap(
        &mut self,
        device: &ID3D11Device5,
        dc: &ID2D1DeviceContext,
        shared: SharedTexture,
    ) -> WinResult<&ID2D1Bitmap1> {
        let key = shared.texture as usize;
        let index = match self.bitmaps.iter().position(|(handle, _)| *handle == key) {
            Some(index) => index,
            None => {
                // SAFETY: NSH keeps this handle live for the current set and draw.
                let texture: ID3D11Texture2D =
                    unsafe { device.OpenSharedResource1(HANDLE(shared.texture)) }?;
                let bitmap = surface_bitmap(dc, &texture, D2D1_BITMAP_OPTIONS_NONE)?;
                self.bitmaps.push((key, bitmap));
                self.bitmaps.len() - 1
            }
        };
        Ok(&self.bitmaps[index].1)
    }
}

impl Compositor {
    pub(super) fn new(adapter: u32, [width, height]: [u32; 2]) -> Result<Self, String> {
        let (device, context) = openvr_overlay::create_d3d11_device(adapter)?;
        let size = D2D_SIZE_U { width, height };
        let init = || -> WinResult<Self> {
            let dxgi: IDXGIDevice = device.cast()?;
            let props = properties(DXGI_FORMAT_R8G8B8A8_UNORM, D2D1_BITMAP_OPTIONS_NONE);
            // SAFETY: The BGRA-capable device backs the context and both empty layer bitmaps.
            let (dc, back, front) = unsafe {
                let dc = D2D1CreateDevice(&dxgi, None)?
                    .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
                let back = dc.CreateBitmap(size, None, 0, &props)?;
                let front = dc.CreateBitmap(size, None, 0, &props)?;
                (dc, back, front)
            };
            let brush = |value| {
                let color = D2D1_COLOR_F {
                    r: value,
                    g: value,
                    b: value,
                    a: 1.0,
                };
                // SAFETY: Direct2D copies the color into a brush on this context.
                unsafe { dc.CreateSolidColorBrush(&color, None) }
            };
            let rings = [(7.0, brush(0.0)?), (5.0, brush(1.0)?)];
            Ok(Self {
                device: device.cast()?,
                context: context.cast()?,
                dc,
                size,
                back,
                front,
                rings,
                imported: None,
                outputs: Vec::with_capacity(MIN_OUTPUT_RING),
                displayed: [None, None],
                cursor: 0,
            })
        };
        init().map_err(|e| format!("create Direct2D overlay compositor: {e}"))
    }

    pub(super) fn reset_imported(&mut self) {
        self.imported = None;
    }

    pub(super) fn upload(&mut self, back: &Pixmap, front: &Pixmap) -> Result<(), String> {
        for (layer, pixels) in [(&self.back, back), (&self.front, front)] {
            if pixels.width() != self.size.width || pixels.height() != self.size.height {
                return Err("overlay layer size does not match the render target".into());
            }
            // SAFETY: The pixmap covers the full bitmap with tightly packed premultiplied RGBA.
            unsafe {
                layer.CopyFromMemory(None, pixels.data().as_ptr().cast(), pixels.width() * 4)
            }
            .map_err(|e| format!("upload overlay layer: {e}"))?;
        }
        Ok(())
    }

    pub(super) fn draw(
        &mut self,
        shared: SharedTexture,
        [x, y]: [i32; 2],
        clip: IntRect,
        dashboard: bool,
        tips: [Option<[u32; 2]>; 2],
        scale: f32,
    ) -> Result<ID3D11Texture2D, String> {
        let dc = &self.dc;
        let imported = match &mut self.imported {
            Some(current) if current.set == shared.set => current,
            slot => slot.insert(
                Imported::new(&self.device, shared)
                    .map_err(|e| format!("open GpuView fence: {e}"))?,
            ),
        };
        let view = imported
            .bitmap(&self.device, dc, shared)
            .map_err(|e| format!("open GpuView texture: {e}"))?;
        let target_ring = self
            .displayed
            .iter()
            .flatten()
            .count()
            .saturating_add(3)
            .max(MIN_OUTPUT_RING);
        let slot = if self.outputs.len() < target_ring {
            let output = Output::new(&self.device, dc, self.size)
                .map_err(|e| format!("create OpenVR render target: {e}"))?;
            self.outputs.push(output);
            self.outputs.len() - 1
        } else {
            let len = self.outputs.len();
            (0..len)
                .map(|offset| (self.cursor + offset) % len)
                .find(|&idx| self.displayed[0] != Some(idx) && self.displayed[1] != Some(idx))
                .expect("output ring always has a non-displayed slot")
        };
        let output = &self.outputs[slot];
        let bounds = D2D_RECT_F {
            left: x as f32,
            top: y as f32,
            right: x as f32 + shared.width as f32,
            bottom: y as f32 + shared.height as f32,
        };
        let clip = D2D_RECT_F {
            left: clip.left() as f32,
            top: clip.top() as f32,
            right: clip.right() as f32,
            bottom: clip.bottom() as f32,
        };
        let nearest = D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR;
        // SAFETY: All images and brushes share the device. The target is distinct from
        // every input, and the clip and draw scopes close before any fallible return.
        unsafe {
            dc.SetTarget(&output.target);
            dc.BeginDraw();
            dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_COPY);
            dc.DrawBitmap(&self.back, None, 1.0, nearest, None, None);
            dc.SetPrimitiveBlend(D2D1_PRIMITIVE_BLEND_SOURCE_OVER);
            dc.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
            dc.DrawBitmap(view, Some(&bounds), 1.0, nearest, None, None);
            dc.PopAxisAlignedClip();
            dc.DrawBitmap(&self.front, None, 1.0, nearest, None, None);
            for [x, y] in tips.into_iter().flatten() {
                let mut circle = D2D1_ELLIPSE::default();
                circle.point.X = x as f32;
                circle.point.Y = y as f32;
                for (radius, brush) in &self.rings {
                    circle.radiusX = radius * scale;
                    circle.radiusY = circle.radiusX;
                    dc.FillEllipse(&circle, brush);
                }
            }
            let draw = dc.EndDraw(None, None);
            dc.SetTarget(None::<&ID2D1Image>);
            draw.map_err(|e| format!("draw OpenVR overlay: {e}"))?;
            // NSH can recycle the input only after the GPU finishes reading it.
            self.context
                .Signal(&imported.fence, shared.value)
                .map_err(|e| format!("signal GpuView fence: {e}"))?;
            self.context.Flush();
        }
        // Rotate across the ring so SteamVR never reads a texture being rewritten.
        let texture = output.texture.clone();
        self.displayed[usize::from(dashboard)] = Some(slot);
        self.cursor = (slot + 1) % self.outputs.len();
        Ok(texture)
    }
}

#[cfg(test)]
pub(crate) fn readback(texture: &ID3D11Texture2D) -> Result<Pixmap, String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: The texture owns a device reference and GetDesc initializes the local descriptor.
    let device = unsafe {
        texture.GetDesc(&mut desc);
        texture.GetDevice()
    }
    .map_err(|e| e.to_string())?;
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        return Err("expected a BGRA8 overlay texture".into());
    }
    let mut pixels = Pixmap::new(desc.Width, desc.Height).ok_or("invalid overlay dimensions")?;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let staging = create_texture(&device, &desc).map_err(|e| e.to_string())?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let stride = desc.Width as usize * 4;
    // SAFETY: The staging texture matches the source layout. Each mapped row contains
    // at least `stride` bytes; no borrow escapes the map or includes row padding.
    unsafe {
        let context = device.GetImmediateContext().map_err(|e| e.to_string())?;
        context.CopyResource(&staging, texture);
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| e.to_string())?;
        for (y, row) in pixels.data_mut().chunks_exact_mut(stride).enumerate() {
            let src = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
            row.copy_from_slice(std::slice::from_raw_parts(src, stride));
            for pixel in row.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        context.Unmap(&staging, 0);
    }
    Ok(pixels)
}
