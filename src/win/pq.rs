//! The screen's picture drawn as P010 (BT.2020 PQ) at the stream's size with the pointer over it, by the same shader
//! a game's own picture is drawn with (game/shader.hlsl): for an HDR show. An HDR desktop is captured in linear scRGB;
//! an 8-bit picture (HDR turned off mid-show) goes into the same stream with SDR's white at the monitor's.

use std::collections::HashMap;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_P010, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_SAMPLE_DESC,
};

use super::game::{shaders, Pointer, CURSOR};
use crate::pipeline::Want;

const POOL: usize = 2;

/// The shader's constants (shader.hlsl).
#[repr(C)]
#[derive(Default)]
struct Constants {
    cur: [f32; 4],
    cursize: [u32; 2],
    from: u32,
    ten: u32,
    white: f32,
    pad: [f32; 3],
    quarter: [f32; 2],
    pad2: [f32; 2],
}

pub(super) struct Pq {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    want: Want,
    white: f32,
    vs: ID3D11VertexShader,
    ps: [ID3D11PixelShader; 2],
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    constants: ID3D11Buffer,
    pointer: ID3D11Buffer,
    pointer_view: ID3D11ShaderResourceView,
    /// The pointer whose picture is in `pointer`.
    pointer_is: isize,
    out: Vec<(ID3D11Texture2D, [ID3D11RenderTargetView; 2])>,
    next: usize,
    views: HashMap<usize, ID3D11ShaderResourceView>,
}

impl Pq {
    pub fn new(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        want: Want,
        white: f32,
    ) -> Result<Pq, String> {
        let code = shaders()?;
        let e = |what: &'static str| move |e: windows::core::Error| format!("HDR {what}: {e}");
        // SAFETY: COM calls on a valid device with complete descriptions and local out-pointers.
        unsafe {
            let mut vs = None;
            dev.CreateVertexShader(&code[0], None, Some(&mut vs))
                .map_err(e("shader"))?;
            let ps = |c: &[u8]| {
                let mut p = None;
                dev.CreatePixelShader(c, None, Some(&mut p))
                    .map(|()| p.expect("made"))
                    .map_err(e("shader"))
            };
            let mut sampler = None;
            dev.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    ..Default::default()
                },
                Some(&mut sampler),
            )
            .map_err(e("sampler"))?;
            let mut raster = None;
            dev.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    ..Default::default()
                },
                Some(&mut raster),
            )
            .map_err(e("rasterizer"))?;
            let buffer = |bytes: usize, bind: D3D11_BIND_FLAG, stride: u32| {
                let mut b = None;
                dev.CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: bytes as u32,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: bind.0 as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: if stride > 0 {
                            D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32
                        } else {
                            0
                        },
                        StructureByteStride: stride,
                    },
                    None,
                    Some(&mut b),
                )
                .map(|()| b.expect("made"))
                .map_err(e("buffer"))
            };
            let pointer = buffer(CURSOR * CURSOR * 4, D3D11_BIND_SHADER_RESOURCE, 4)?;
            let mut pointer_view = None;
            dev.CreateShaderResourceView(&pointer, None, Some(&mut pointer_view))
                .map_err(e("pointer"))?;
            let out = (0..POOL)
                .map(|_| {
                    let mut t = None;
                    dev.CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: want.width,
                            Height: want.height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_P010,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                            CPUAccessFlags: 0,
                            MiscFlags: 0,
                        },
                        None,
                        Some(&mut t),
                    )
                    .map_err(e("P010 picture"))?;
                    let t: ID3D11Texture2D = t.expect("made");
                    let view = |f: DXGI_FORMAT| {
                        let mut v = None;
                        dev.CreateRenderTargetView(
                            &t,
                            Some(&D3D11_RENDER_TARGET_VIEW_DESC {
                                Format: f,
                                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                                },
                            }),
                            Some(&mut v),
                        )
                        .map(|()| v.expect("made"))
                        .map_err(e("P010 view"))
                    };
                    let views = [
                        view(DXGI_FORMAT_R16_UNORM)?,
                        view(DXGI_FORMAT_R16G16_UNORM)?,
                    ];
                    Ok((t, views))
                })
                .collect::<Result<_, String>>()?;
            Ok(Pq {
                dev: dev.clone(),
                ctx: ctx.clone(),
                want,
                white,
                vs: vs.expect("made"),
                ps: [ps(&code[1])?, ps(&code[2])?],
                sampler: sampler.expect("made"),
                raster: raster.expect("made"),
                constants: buffer(
                    std::mem::size_of::<Constants>(),
                    D3D11_BIND_CONSTANT_BUFFER,
                    0,
                )?,
                pointer,
                pointer_view: pointer_view.expect("made"),
                pointer_is: 0,
                out,
                next: 0,
                views: HashMap::new(),
            })
        }
    }

    /// The textures drawn from are others now (a new mode): the views of the old ones go.
    pub fn renew(&mut self) {
        self.views.clear();
    }

    /// `src` (kept by the caller, its pool's) as the stream's picture, the pointer at `at` (parts of the picture).
    pub(super) fn draw(
        &mut self,
        src: &ID3D11Texture2D,
        pointer: Option<(&Pointer, [f32; 4])>,
    ) -> Result<ID3D11Texture2D, String> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: COM calls on valid objects of one device; slices and structs outlive the calls that read them.
        unsafe {
            src.GetDesc(&mut d);
            let key = src.as_raw() as usize;
            if !self.views.contains_key(&key) {
                let mut v = None;
                self.dev
                    .CreateShaderResourceView(src, None, Some(&mut v))
                    .map_err(|e| format!("HDR picture's view: {e}"))?;
                self.views.insert(key, v.expect("made"));
            }
            let (w, h) = (self.want.width, self.want.height);
            let mut k = Constants {
                from: if d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                    2
                } else {
                    0
                },
                ten: 1,
                white: self.white,
                quarter: [0.5 / w as f32, 0.5 / h as f32],
                ..Default::default()
            };
            if let Some((p, at)) = pointer {
                if self.pointer_is != p.id {
                    self.pointer_is = p.id;
                    let area = D3D11_BOX {
                        left: 0,
                        top: 0,
                        front: 0,
                        right: p.pixels.len() as u32 * 4,
                        bottom: 1,
                        back: 1,
                    };
                    self.ctx.UpdateSubresource(
                        &self.pointer,
                        0,
                        Some(&area),
                        p.pixels.as_ptr().cast(),
                        0,
                        0,
                    );
                }
                k.cur = at;
                k.cursize = [p.size.0, p.size.1];
            }
            let c = &self.ctx;
            c.UpdateSubresource(&self.constants, 0, None, (&raw const k).cast(), 0, 0);
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vs, None);
            c.PSSetShaderResources(
                0,
                Some(&[
                    Some(self.views[&key].clone()),
                    Some(self.pointer_view.clone()),
                ]),
            );
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            c.RSSetState(&self.raster);
            let (t, views) = &self.out[self.next];
            for (i, v) in views.iter().enumerate() {
                c.OMSetRenderTargets(Some(&[Some(v.clone())]), None);
                c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: (w >> i) as f32,
                    Height: (h >> i) as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                c.PSSetShader(&self.ps[i], None);
                c.Draw(3, 0);
            }
            c.OMSetRenderTargets(None, None);
            c.PSSetShaderResources(0, Some(&[None, None]));
            self.next = (self.next + 1) % POOL;
            Ok(t.clone())
        }
    }
}
