//! A picture drawn as the encoder takes it (NV12, or P010 in BT.2020 PQ) at the stream's size, its aspect kept, with
//! the pointer over it, by the same shader a game's own picture is drawn with in the game (game/shader.hlsl): the
//! screen's for an HDR show, and a Vulkan game's. An HDR desktop is captured in linear scRGB;
//! an 8-bit picture (HDR turned off mid-show) goes into the same stream with SDR's white at the monitor's.

use std::collections::HashMap;

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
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
        let e = |what: &'static str| {
            move |e: windows::core::Error| format!("the picture's {what}: {e}")
        };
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
            let (format, planes) = if want.ten {
                (
                    DXGI_FORMAT_P010,
                    [DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM],
                )
            } else {
                (
                    DXGI_FORMAT_NV12,
                    [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM],
                )
            };
            let out = (0..POOL)
                .map(|_| {
                    let mut t = None;
                    dev.CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: want.width,
                            Height: want.height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: format,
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
                    .map_err(e("picture"))?;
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
                        .map_err(e("view"))
                    };
                    let views = [view(planes[0])?, view(planes[1])?];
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

    /// `src` (kept by the caller, its pool's) as the stream's picture, the pointer at `at` (parts of the picture). `hdr`: its
    /// 10 bits are PQ.
    pub(super) fn draw(
        &mut self,
        src: &ID3D11Texture2D,
        hdr: bool,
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
                    .map_err(|e| format!("the picture's view: {e}"))?;
                self.views.insert(key, v.expect("made"));
            }
            let (x, y, w, h) =
                crate::game::fit((d.Width, d.Height), (self.want.width, self.want.height));
            let bars = (w, h) != (self.want.width, self.want.height);
            // Limited range's black and no colour, in the planes' own 0..1.
            let (black, grey) = if self.want.ten {
                (4096.0 / 65535.0, 32768.0 / 65535.0)
            } else {
                (16.0 / 255.0, 128.0 / 255.0)
            };
            let mut k = Constants {
                from: match d.Format {
                    DXGI_FORMAT_R16G16B16A16_FLOAT => 2,
                    DXGI_FORMAT_R10G10B10A2_UNORM if hdr => 1,
                    _ => 0,
                },
                ten: self.want.ten as u32,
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
                if bars {
                    c.ClearRenderTargetView(
                        v,
                        &[if i == 0 { black } else { grey }, grey, 0.0, 0.0],
                    );
                }
                c.OMSetRenderTargets(Some(&[Some(v.clone())]), None);
                c.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: (x >> i) as f32,
                    TopLeftY: (y >> i) as f32,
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

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    fn half(f: f32) -> u16 {
        let b = f.to_bits();
        if f == 0.0 {
            return 0;
        }
        (((b >> 23) as i32 - 127 + 15) << 10) as u16 | (b >> 13 & 0x3ff) as u16
    }

    /// One colour drawn into a 64x64 stream picture: Y, Cb, Cr in the middle, and Y at the top.
    fn drawn(format: DXGI_FORMAT, pixel: &[u8], size: (u32, u32), ten: bool) -> Option<[u32; 4]> {
        // SAFETY: COM calls on a device made here, with complete descriptions; mapped rows are read within them.
        unsafe {
            let made = [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP]
                .iter()
                .find_map(|t| {
                    let (mut d, mut c) = (None, None);
                    D3D11CreateDevice(
                        None,
                        *t,
                        Default::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut d),
                        None,
                        Some(&mut c),
                    )
                    .ok()?;
                    Some((d?, c?))
                });
            let (dev, ctx) = made?;
            let want = Want {
                width: 64,
                height: 64,
                fps: 60,
                ten,
            };
            // A device that cannot draw into such a picture has no such show either (WARP on some runners).
            let mut pq = match Pq::new(&dev, &ctx, want, 200.0) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("not checked: {e}");
                    return None;
                }
            };
            let row: Vec<u8> = pixel.repeat((size.0 * size.1) as usize);
            let mut d = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: row.as_ptr().cast(),
                SysMemPitch: size.0 * pixel.len() as u32,
                SysMemSlicePitch: 0,
            };
            let mut src = None;
            dev.CreateTexture2D(&d, Some(&init), Some(&mut src))
                .unwrap();
            let out = pq.draw(&src.unwrap(), true, None).unwrap();
            out.GetDesc(&mut d);
            d.Usage = D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut read = None;
            dev.CreateTexture2D(&d, None, Some(&mut read)).unwrap();
            let read = read.unwrap();
            ctx.CopyResource(&read, &out);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&read, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let bytes = 1 + ten as usize;
            let at = |line: usize, n: usize| {
                let p = m.pData.cast::<u8>().add(line * m.RowPitch as usize);
                if ten {
                    (p.add(n * bytes).cast::<u16>().read_unaligned() >> 6) as u32
                } else {
                    p.add(n).read() as u32
                }
            };
            let r = [at(32, 32), at(64 + 16, 32), at(64 + 16, 33), at(0, 32)];
            ctx.Unmap(&read, 0);
            Some(r)
        }
    }

    fn near(got: Option<[u32; 4]>, want: [u32; 4]) {
        if let Some(g) = got {
            assert!(
                g.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 2),
                "{g:?}, not {want:?}"
            );
        }
    }

    #[test]
    fn red_is_bt709s_red_and_a_wide_picture_has_bars() {
        let red = [0, 0, 255, 255];
        let f = DXGI_FORMAT_B8G8R8A8_UNORM;
        near(drawn(f, &red, (64, 64), false), [63, 102, 240, 63]);
        near(drawn(f, &red, (64, 32), false), [63, 102, 240, 16]);
    }

    #[test]
    fn an_hdr_picture_is_pq_and_rolls_off_for_sdr() {
        let scrgb = |v: f32| -> Vec<u8> {
            [half(v), half(v), half(v), half(1.0)]
                .iter()
                .flat_map(|h| h.to_le_bytes())
                .collect()
        };
        let f = DXGI_FORMAT_R16G16B16A16_FLOAT;
        // 200 nits are 0.5791 of PQ, 1000 are 0.7518 (SMPTE ST 2084), in ten limited bits.
        near(drawn(f, &scrgb(2.5), (64, 64), true), [571, 512, 512, 571]);
        near(drawn(f, &scrgb(12.5), (64, 64), true), [723, 512, 512, 723]);
        // SDR's white (200 nits here) keeps room above it; five times that is close to the stream's white.
        near(drawn(f, &scrgb(2.5), (64, 64), false), [222, 128, 128, 222]);
        near(
            drawn(f, &scrgb(12.5), (64, 64), false),
            [234, 128, 128, 234],
        );
    }
}
