//! Draws the decoded pictures into a window, as large as possible with their aspect ratio.

use crate::bars::{DARK, Line, Profile};
use crate::decoder::{Layout, Picture, Pixels};
use crate::overlay::{Painter, Scene};
use std::sync::Arc;
use windows::Win32::Foundation::{E_FAIL, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_core::{Error, Interface, PCSTR, Result, s};

/// NV12 to RGB. A triangle which covers everything, without any vertices of its own.
const SHADER: &str = r"
cbuffer Look : register(b0) { float4 area; float4 range; float4 colours; };
Texture2D<float> brightness : register(t0);
Texture2D<float2> colour : register(t1);
SamplerState smooth_sampler : register(s0);
struct Corner { float4 position : SV_Position; float2 at : TEXCOORD0; };
Corner vertex(uint id : SV_VertexID) {
    Corner corner;
    float2 at = float2((id << 1) & 2, id & 2);
    corner.position = float4(at * float2(2, -2) + float2(-1, 1), 0, 1);
    corner.at = at;
    return corner;
}
float4 pixel(Corner corner) : SV_Target {
    float2 at = clamp(area.xy + corner.at * (area.zw - area.xy), area.xy + range.zw, area.zw - range.zw);
    float y = (brightness.Sample(smooth_sampler, at) - range.x) * range.y;
    float2 c = colour.Sample(smooth_sampler, at) - 128.0 / 255.0;
    float3 rgb = float3(y + colours.x * c.y, y - colours.y * c.x - colours.z * c.y, y + colours.w * c.x);
    return float4(saturate(rgb), 1);
}
// Row 0: the columns of the picture; row 1: its rows. The brightest place, and how much is lit.
float4 profile(Corner corner) : SV_Target {
    float2 size = round((area.zw - area.xy) / range.zw);
    bool is_column = corner.position.y < 1;
    float along = floor(corner.position.x) + 0.5;
    float across = is_column ? size.y : size.x;
    float brightest = 0, lit = 0, count = 0;
    if (along > (is_column ? size.x : size.y)) return 0;
    // (each place is the mean of two)
    [loop] for (float i = 1; i < across; i += 2) {
        float2 at = is_column ? float2(along, i) : float2(i, along);
        float y = (brightness.SampleLevel(smooth_sampler, area.xy + at * range.zw, 0) - range.x) * range.y;
        brightest = max(brightest, y);
        lit += y > colours.x ? 1 : 0;
        count += 1;
    }
    return float4(saturate(brightest), lit / max(count, 1), 0, 1);
}
Texture2D<float4> picture : register(t0);
float4 plain(Corner corner) : SV_Target { return float4(picture.Sample(smooth_sampler, corner.at).rgb, 1); }
cbuffer Over : register(b1) { float4 opacity; };
float4 over(Corner corner) : SV_Target { return picture.Sample(smooth_sampler, corner.at) * opacity.x; }
";

/// The constants of the shader.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    /// the visible part of the texture (left, top, right, bottom), 0 to 1
    area: [f32; 4],
    /// black, the factor for the brightness, half a dot of the colours (across, down)
    range: [f32; 4],
    /// red from Cr, green from Cb and Cr, blue from Cb
    colours: [f32; 4],
}

impl Look {
    fn new(layout: &Layout) -> Self {
        let (width, height) = (layout.width as f32, layout.height as f32);
        let RECT { left, top, right, bottom } = layout.visible;
        let (black, light, scale) =
            if layout.is_full_range { (0., 1., 1.) } else { (16. / 255., 255. / 219., 255. / 224.) };
        let colours = if layout.is_601 {
            [1.402, 0.344_136, 0.714_136, 1.772]
        } else {
            [1.5748, 0.187_324, 0.468_124, 1.8556]
        };
        Self {
            area: [left as f32 / width, top as f32 / height, right as f32 / width, bottom as f32 / height],
            range: [black, light, 1. / width, 1. / height],
            colours: colours.map(|factor: f32| factor * scale),
        }
    }
}

/// Where a picture goes in a window: in the middle.
pub fn fit((width, height): (u32, u32), (wide, high): (u32, u32)) -> (f32, f32, f32, f32) {
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (wide as f32 / width).min(high as f32 / height);
    let (w, h) = ((width * scale).round().max(1.), (height * scale).round().max(1.));
    (((wide as f32 - w) / 2.).floor(), ((high as f32 - h) / 2.).floor(), w, h)
}

fn missing() -> Error {
    Error::new(E_FAIL, "Direct3D gave nothing")
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source is as long as told; the blob is read as long as it exists
    unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )?;
        let code = code.ok_or_else(missing)?;
        Ok(std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()).to_vec())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// NV12 of the graphics card
    OnCard,
    /// NV12 in two parts
    InMemory,
    /// RGB, which somebody else draws
    Plain,
}

/// The textures the shader reads.
struct Source {
    layout: Layout,
    kind: Kind,
    textures: Vec<ID3D11Texture2D>,
    views: [Option<ID3D11ShaderResourceView>; 2],
}

impl Source {
    /// What is to be seen of the texture: the picture, or this part of it.
    fn visible(&self, cut: Option<RECT>) -> RECT {
        let all = self.layout.visible;
        let Some(cut) = cut.filter(|_| self.kind != Kind::Plain) else { return all };
        let part = RECT {
            left: all.left + cut.left,
            top: all.top + cut.top,
            right: (all.left + cut.right).min(all.right),
            bottom: (all.top + cut.bottom).min(all.bottom),
        };
        if part.left < part.right && part.top < part.bottom { part } else { all }
    }

    fn size(&self, cut: Option<RECT>) -> (u32, u32) {
        Layout { visible: self.visible(cut), ..self.layout }.size()
    }
}

/// The controls over the picture.
#[derive(Clone)]
pub struct Overlay {
    pub scene: Arc<Scene>,
    /// 0 to 1, while they come and go
    pub opacity: f32,
}

/// What draws them, and the last ones.
struct Over {
    painter: Painter,
    pixel: ID3D11PixelShader,
    blend: ID3D11BlendState,
    opacity: ID3D11Buffer,
    scene: Option<Arc<Scene>>,
    texture: Option<(ID3D11Texture2D, Option<ID3D11ShaderResourceView>)>,
}

/// A profile the graphics card works on.
struct Asked {
    target: ID3D11Texture2D,
    view: Option<ID3D11RenderTargetView>,
    /// the same, for the processor
    copy: ID3D11Texture2D,
    /// of the picture
    size: (u32, u32),
    is_pending: bool,
}

pub struct Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    chain: IDXGISwapChain1,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    plain: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    constants: ID3D11Buffer,
    target: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    source: Option<Source>,
    /// only this part of the picture is shown
    cut: Option<RECT>,
    profile: ID3D11PixelShader,
    /// as `constants`, for the profile
    whole: ID3D11Buffer,
    asked: Option<Asked>,
    over: Over,
}

/// The device: the graphics card if there is one, else the processor. True: it can decode video, too.
pub fn create_device() -> Result<(ID3D11Device, bool)> {
    let ways = [
        (D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, true),
        (D3D_DRIVER_TYPE_HARDWARE, D3D11_CREATE_DEVICE_FLAG(0), false),
        (D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_FLAG(0), false),
    ];
    let mut last = missing();
    for (kind, flags, has_video) in ways {
        let mut device = None;
        // SAFETY: valid arguments
        let result = unsafe {
            D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                flags | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        match (result, device) {
            (Ok(()), Some(device)) => {
                // the decoder has threads of its own
                if let Ok(lock) = device.cast::<ID3D11Multithread>() {
                    // SAFETY: a call without requirements
                    unsafe {
                        let _ = lock.SetMultithreadProtected(true);
                    }
                }
                // (three pictures may wait for the screen otherwise)
                if let Ok(queue) = device.cast::<IDXGIDevice1>() {
                    // SAFETY: a call without requirements
                    let _ = unsafe { queue.SetMaximumFrameLatency(1) };
                }
                return Ok((device, has_video));
            }
            (Err(e), _) => last = e,
            _ => {}
        }
    }
    Err(last)
}

/// The name of the graphics card.
pub fn device_name(device: &ID3D11Device) -> String {
    // SAFETY: COM calls without requirements
    let description = unsafe {
        device
            .cast::<IDXGIDevice>()
            .and_then(|device| device.GetAdapter())
            .and_then(|adapter| adapter.GetDesc())
    };
    description.map_or_else(
        |_| "an unknown device".into(),
        |description| {
            let name = &description.Description;
            String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())])
        },
    )
}

impl Renderer {
    pub fn new(device: &ID3D11Device, window: HWND) -> Result<Self> {
        let vertex_code = compile(s!("vertex"), s!("vs_5_0"))?;
        let (pixel_code, plain_code) =
            (compile(s!("pixel"), s!("ps_5_0"))?, compile(s!("plain"), s!("ps_5_0"))?);
        // SAFETY: COM calls with valid arguments; the window belongs to this process
        unsafe {
            let context = device.GetImmediateContext()?;
            let factory: IDXGIFactory2 = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let description = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let chain = factory.CreateSwapChainForHwnd(device, window, &description, None, None)?;
            factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER)?;
            let (mut vertex, mut pixel, mut plain) = (None, None, None);
            let (mut over, mut blend, mut opacity) = (None, None, None);
            let (mut sampler, mut constants, mut whole, mut profile) = (None, None, None, None);
            device.CreatePixelShader(&compile(s!("profile"), s!("ps_5_0"))?, None, Some(&mut profile))?;
            device.CreateVertexShader(&vertex_code, None, Some(&mut vertex))?;
            device.CreatePixelShader(&pixel_code, None, Some(&mut pixel))?;
            device.CreatePixelShader(&plain_code, None, Some(&mut plain))?;
            device.CreatePixelShader(&compile(s!("over"), s!("ps_5_0"))?, None, Some(&mut over))?;
            let mut blending = D3D11_BLEND_DESC::default();
            // (the colours of the controls are multiplied by their opacity already)
            blending.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            device.CreateBlendState(&blending, Some(&mut blend))?;
            let sampling = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ..Default::default()
            };
            device.CreateSamplerState(&sampling, Some(&mut sampler))?;
            let buffer = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Look>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            device.CreateBuffer(&buffer, None, Some(&mut constants))?;
            device.CreateBuffer(&buffer, None, Some(&mut whole))?;
            let buffer = D3D11_BUFFER_DESC { ByteWidth: 16, ..buffer };
            device.CreateBuffer(&buffer, None, Some(&mut opacity))?;
            let over = Over {
                painter: Painter::new()?,
                pixel: over.ok_or_else(missing)?,
                blend: blend.ok_or_else(missing)?,
                opacity: opacity.ok_or_else(missing)?,
                scene: None,
                texture: None,
            };
            Ok(Self {
                device: device.clone(),
                context,
                chain,
                vertex: vertex.ok_or_else(missing)?,
                pixel: pixel.ok_or_else(missing)?,
                plain: plain.ok_or_else(missing)?,
                sampler: sampler.ok_or_else(missing)?,
                constants: constants.ok_or_else(missing)?,
                target: None,
                size: (0, 0),
                source: None,
                cut: None,
                profile: profile.ok_or_else(missing)?,
                whole: whole.ok_or_else(missing)?,
                asked: None,
                over,
            })
        }
    }

    fn texture(&self, width: u32, height: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
        self.texture_for(D3D11_BIND_SHADER_RESOURCE, width, height, format)
    }

    fn texture_for(
        &self,
        use_for: D3D11_BIND_FLAG,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<ID3D11Texture2D> {
        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: use_for.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: valid arguments
        unsafe { self.device.CreateTexture2D(&description, None, Some(&mut texture))? };
        texture.ok_or_else(missing)
    }

    fn view(
        &self,
        texture: &ID3D11Texture2D,
        format: DXGI_FORMAT,
    ) -> Result<Option<ID3D11ShaderResourceView>> {
        let description = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
            },
        };
        let mut view = None;
        // SAFETY: valid arguments
        unsafe { self.device.CreateShaderResourceView(texture, Some(&description), Some(&mut view))? };
        Ok(view)
    }

    /// A picture in RGB, which somebody else draws into: the next [`Self::draw`] shows it.
    pub fn canvas(&mut self, (width, height): (u32, u32)) -> Result<ID3D11Texture2D> {
        let visible = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
        let layout = Layout { width, height, visible, ..Layout::default() };
        if let Some(source) = self.source.as_ref().filter(|s| s.layout == layout && s.kind == Kind::Plain) {
            return Ok(source.textures[0].clone());
        }
        self.source = None;
        let format = DXGI_FORMAT_B8G8R8A8_UNORM;
        let use_for = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        let texture = self.texture_for(use_for, width, height, format)?;
        let views = [self.view(&texture, format)?, None];
        self.source = Some(Source { layout, kind: Kind::Plain, textures: vec![texture.clone()], views });
        Ok(texture)
    }

    /// The last picture isn't shown again. The window becomes black.
    pub fn forget(&mut self) {
        (self.source, self.cut) = (None, None);
        (self.over.scene, self.over.texture) = (None, None);
        let _ = self.draw(self.size, None);
    }

    /// Textures for pictures of this kind.
    fn prepare(&mut self, layout: Layout, is_on_card: bool) -> Result<()> {
        let kind = if is_on_card { Kind::OnCard } else { Kind::InMemory };
        if self.source.as_ref().is_some_and(|s| s.layout == layout && s.kind == kind) {
            return Ok(());
        }
        (self.source, self.asked) = (None, None);
        // (NV12 has sides with even numbers)
        let (width, height) = (layout.width.next_multiple_of(2), layout.height.next_multiple_of(2));
        let (brightness, colour) = (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM);
        let (textures, views) = if is_on_card {
            let texture = self.texture(width, height, DXGI_FORMAT_NV12)?;
            let views = [self.view(&texture, brightness)?, self.view(&texture, colour)?];
            (vec![texture], views)
        } else {
            let first = self.texture(width, height, brightness)?;
            let second = self.texture(width / 2, height / 2, colour)?;
            let views = [self.view(&first, brightness)?, self.view(&second, colour)?];
            (vec![first, second], views)
        };
        self.source = Some(Source { layout, kind, textures, views });
        self.set_constants();
        Ok(())
    }

    fn set_constants(&self) {
        let Some(source) = &self.source else { return };
        let whole = Look::new(&source.layout);
        let part = Look::new(&Layout { visible: source.visible(self.cut), ..source.layout });
        // (the limit for a place that is lit takes the place of a colour)
        let whole = Look { colours: [f32::from(DARK) / 255., 0., 0., 0.], ..whole };
        for (look, buffer) in [(&part, &self.constants), (&whole, &self.whole)] {
            // SAFETY: the structure is as large as the buffer
            unsafe {
                self.context.UpdateSubresource(buffer, 0, None, std::ptr::from_ref(look).cast(), 0, 0);
            }
        }
    }

    /// From now on only this part of the picture is shown.
    pub fn cut(&mut self, part: Option<RECT>) {
        if self.cut != part {
            self.cut = part;
            self.set_constants();
        }
    }

    /// Lets the graphics card look at the picture; [`Self::take_profile`] has the result later. Nobody waits for
    /// it. False: it's still busy with the last one, or there is no picture.
    pub fn start_profile(&mut self) -> Result<bool> {
        if self.asked.as_ref().is_some_and(|asked| asked.is_pending) {
            return Ok(false);
        }
        let Some(source) = self.source.as_ref().filter(|source| source.kind != Kind::Plain) else {
            return Ok(false);
        };
        let size = source.layout.size();
        if self.asked.is_none() {
            let (length, format) = (size.0.max(size.1), DXGI_FORMAT_R8G8_UNORM);
            let target = self.texture_for(D3D11_BIND_RENDER_TARGET, length, 2, format)?;
            let mut description = D3D11_TEXTURE2D_DESC::default();
            let (mut view, mut copy) = (None, None);
            // SAFETY: valid arguments
            unsafe {
                target.GetDesc(&mut description);
                description.Usage = D3D11_USAGE_STAGING;
                description.BindFlags = 0;
                description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                self.device.CreateTexture2D(&description, None, Some(&mut copy))?;
                self.device.CreateRenderTargetView(&target, None, Some(&mut view))?;
            }
            let copy = copy.ok_or_else(missing)?;
            self.asked = Some(Asked { target, view, copy, size, is_pending: false });
        }
        let (Some(asked), Some(source)) = (&mut self.asked, &self.source) else { return Ok(false) };
        let context = &self.context;
        let port = D3D11_VIEWPORT {
            Width: size.0.max(size.1) as f32,
            Height: 2.,
            MaxDepth: 1.,
            ..Default::default()
        };
        // SAFETY: COM calls with valid arguments; the two textures are alike
        unsafe {
            context.OMSetRenderTargets(Some(std::slice::from_ref(&asked.view)), None);
            context.RSSetViewports(Some(&[port]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(&self.profile, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.whole.clone())]));
            context.PSSetShaderResources(0, Some(&source.views));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(None, None);
            context.CopyResource(&asked.copy, &asked.target);
            context.Flush();
        }
        asked.is_pending = true;
        Ok(true)
    }

    /// What the graphics card has found so far doesn't count any more.
    pub fn forget_profile(&mut self) {
        self.asked = None;
    }

    /// The result, once: None if it isn't there yet.
    pub fn take_profile(&mut self) -> Result<Option<Profile>> {
        let Some(asked) = self.asked.as_mut().filter(|asked| asked.is_pending) else { return Ok(None) };
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        let flags = D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32;
        // SAFETY: a texture for the processor; an error if the graphics card still writes to it
        match unsafe { self.context.Map(&asked.copy, 0, D3D11_MAP_READ, flags, Some(&mut map)) } {
            Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(None),
            result => result?,
        }
        asked.is_pending = false;
        let line = |row: usize, length: u32| {
            // SAFETY: a row has at least two bytes for each place, and there are two rows
            let bytes = unsafe {
                let start = map.pData.cast::<u8>().add(row * map.RowPitch as usize);
                std::slice::from_raw_parts(start, 2 * length as usize)
            };
            bytes.chunks_exact(2).map(|pair| Line { brightest: pair[0], lit: pair[1] }).collect()
        };
        let profile = Profile { columns: line(0, asked.size.0), rows: line(1, asked.size.1) };
        // SAFETY: it's mapped, and nothing of it is used after this
        unsafe { self.context.Unmap(&asked.copy, 0) };
        Ok(Some(profile))
    }

    /// Takes a picture over; [`Self::draw`] shows it.
    pub fn load(&mut self, picture: &Picture) -> Result<()> {
        let layout = picture.layout;
        self.prepare(layout, matches!(picture.pixels, Pixels::Texture(..)))?;
        let source = self.source.as_ref().ok_or_else(missing)?;
        match &picture.pixels {
            Pixels::Texture(texture, index) => {
                let part = D3D11_BOX {
                    right: layout.width.next_multiple_of(2),
                    bottom: layout.height.next_multiple_of(2),
                    back: 1,
                    ..Default::default()
                };
                // SAFETY: both are NV12 on this device; the part isn't larger than the target
                unsafe {
                    self.context.CopySubresourceRegion(
                        &source.textures[0],
                        0,
                        0,
                        0,
                        0,
                        texture,
                        *index,
                        Some(&part),
                    );
                }
            }
            Pixels::Memory(data) => {
                let (stride, rows) = (layout.stride as usize, layout.height as usize);
                let colour = data.get(stride * rows..).filter(|rest| rest.len() >= stride * (rows / 2));
                let colour = colour.ok_or_else(missing)?;
                let part = |width: u32, height: u32| D3D11_BOX {
                    right: width,
                    bottom: height,
                    back: 1,
                    ..Default::default()
                };
                // SAFETY: each part lies within its texture, and the memory has all of its rows
                unsafe {
                    let context = &self.context;
                    let whole = part(layout.width, layout.height);
                    let half = part(layout.width / 2, layout.height / 2);
                    context.UpdateSubresource(
                        &source.textures[0],
                        0,
                        Some(&whole),
                        data.as_ptr().cast(),
                        layout.stride,
                        0,
                    );
                    context.UpdateSubresource(
                        &source.textures[1],
                        0,
                        Some(&half),
                        colour.as_ptr().cast(),
                        layout.stride,
                        0,
                    );
                }
            }
        }
        Ok(())
    }

    /// Makes the texture with these controls, if they are others than before.
    fn paint(&mut self, scene: &Arc<Scene>) -> Result<()> {
        if self.over.scene.as_ref().is_some_and(|last| Arc::ptr_eq(last, scene)) {
            return Ok(());
        }
        let size = (scene.size.0.max(1) as u32, scene.size.1.max(1) as u32);
        let is_same_size = self.over.scene.as_ref().is_some_and(|last| last.size == scene.size);
        self.over.scene = None;
        if !is_same_size || self.over.texture.is_none() {
            let format = DXGI_FORMAT_B8G8R8A8_UNORM;
            let use_for = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
            let texture = self.texture_for(use_for, size.0, size.1, format)?;
            let view = self.view(&texture, format)?;
            self.over.texture = Some((texture, view));
        }
        let (texture, _) = self.over.texture.as_ref().ok_or_else(missing)?;
        self.over.painter.paint(scene, texture)?;
        self.over.scene = Some(scene.clone());
        Ok(())
    }

    /// The size of what [`Self::draw_picture`] draws.
    pub fn picture_size(&self) -> Option<(u32, u32)> {
        self.source.as_ref().map(|source| source.size(self.cut))
    }

    /// Draws the last picture into something of this size, in the middle.
    pub fn draw_picture(&self, target: &ID3D11RenderTargetView, size: (u32, u32)) {
        let Some(source) = &self.source else { return };
        let context = &self.context;
        let (x, y, width, height) = fit(source.size(self.cut), size);
        let port = D3D11_VIEWPORT {
            TopLeftX: x,
            TopLeftY: y,
            Width: width,
            Height: height,
            MinDepth: 0.,
            MaxDepth: 1.,
        };
        // SAFETY: COM calls with valid arguments
        unsafe {
            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            context.RSSetViewports(Some(&[port]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(if source.kind == Kind::Plain { &self.plain } else { &self.pixel }, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShaderResources(0, Some(&source.views));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.Draw(3, 0);
            // (they are written to before the next picture)
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(None, None);
        }
    }

    /// Shows the last picture in a window of this size, and the controls over it.
    pub fn draw(&mut self, size: (u32, u32), overlay: Option<&Overlay>) -> Result<()> {
        if size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        // (without them the picture is still there)
        let overlay = overlay.filter(|overlay| self.paint(&overlay.scene).is_ok());
        // SAFETY: COM calls with valid arguments; nothing holds the buffers when their size changes
        unsafe {
            if self.size != size || self.target.is_none() {
                self.target = None;
                self.context.OMSetRenderTargets(None, None);
                self.chain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                let buffer: ID3D11Texture2D = self.chain.GetBuffer(0)?;
                let mut target = None;
                self.device.CreateRenderTargetView(&buffer, None, Some(&mut target))?;
                (self.target, self.size) = (target, size);
            }
            let Some(target) = &self.target else { return Err(missing()) };
            let context = &self.context;
            context.ClearRenderTargetView(target, &[0., 0., 0., 1.]);
            self.draw_picture(target, size);
            if let (Some(overlay), Some((_, view))) = (overlay, &self.over.texture) {
                let port = D3D11_VIEWPORT {
                    Width: overlay.scene.size.0 as f32,
                    Height: overlay.scene.size.1 as f32,
                    MaxDepth: 1.,
                    ..Default::default()
                };
                let opacity = [overlay.opacity, 0., 0., 0.];
                context.UpdateSubresource(&self.over.opacity, 0, None, (&raw const opacity).cast(), 0, 0);
                context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
                context.OMSetBlendState(&self.over.blend, None, u32::MAX);
                context.RSSetViewports(Some(&[port]));
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.VSSetShader(&self.vertex, None);
                context.PSSetShader(&self.over.pixel, None);
                context.PSSetConstantBuffers(1, Some(&[Some(self.over.opacity.clone())]));
                context.PSSetShaderResources(0, Some(std::slice::from_ref(view)));
                context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                context.Draw(3, 0);
                context.PSSetShaderResources(0, Some(&[None]));
                context.OMSetBlendState(None, None, u32::MAX);
            }
            // at once: the desktop shows the newest one at its next picture, without tearing
            self.chain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_aspect_ratio() {
        assert_eq!(fit((1920, 1080), (960, 540)), (0., 0., 960., 540.));
        assert_eq!(fit((500, 1000), (1000, 1000)), (250., 0., 500., 1000.));
        assert_eq!(fit((1000, 500), (1000, 1000)), (0., 250., 1000., 500.));
        assert_eq!(fit((0, 0), (10, 20)), (0., 5., 10., 10.));
    }

    #[test]
    fn the_shader_compiles() {
        assert!(!compile(s!("vertex"), s!("vs_5_0")).unwrap().is_empty());
        assert!(!compile(s!("pixel"), s!("ps_5_0")).unwrap().is_empty());
        assert!(!compile(s!("plain"), s!("ps_5_0")).unwrap().is_empty());
        assert!(!compile(s!("profile"), s!("ps_5_0")).unwrap().is_empty());
        assert!(!compile(s!("over"), s!("ps_5_0")).unwrap().is_empty());
    }
}
