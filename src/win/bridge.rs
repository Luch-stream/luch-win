//! A picture from one GPU to another, through memory: for an encoder on the PC's second GPU, and for a game drawn on
//! another GPU than the monitor's (a laptop with two). A copy out, a copy in: 0.5-0.9 ms at 1080p.

use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_MAP_WRITE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC};

/// Pictures on the far side: the one being encoded is not written over.
const POOL: usize = 2;

pub struct Bridge {
    from: ID3D11DeviceContext,
    to: ID3D11DeviceContext,
    out: ID3D11Texture2D,
    into: ID3D11Texture2D,
    pool: Vec<ID3D11Texture2D>,
    next: usize,
    /// Bytes of a row, and rows with the chroma's.
    row: usize,
    rows: usize,
}

impl Bridge {
    /// For NV12 or P010 pictures of `size`.
    pub fn new(
        (from, from_ctx): (&ID3D11Device, &ID3D11DeviceContext),
        (to, to_ctx): (&ID3D11Device, &ID3D11DeviceContext),
        size: (u32, u32),
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Self> {
        let make = |dev: &ID3D11Device, usage, cpu, bind| {
            let d = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: usage,
                BindFlags: bind,
                CPUAccessFlags: cpu,
                MiscFlags: 0,
            };
            let mut t = None;
            // SAFETY: a complete description and a local out-pointer.
            unsafe { dev.CreateTexture2D(&d, None, Some(&mut t)) }
                .map(|()| t.expect("a texture made"))
        };
        Ok(Bridge {
            out: make(from, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32, 0)?,
            into: make(to, D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_WRITE.0 as u32, 0)?,
            pool: (0..POOL)
                .map(|_| {
                    make(
                        to,
                        D3D11_USAGE_DEFAULT,
                        0,
                        D3D11_BIND_RENDER_TARGET.0 as u32,
                    )
                })
                .collect::<Result<_, _>>()?,
            from: from_ctx.clone(),
            to: to_ctx.clone(),
            next: 0,
            row: size.0 as usize * if format == DXGI_FORMAT_P010 { 2 } else { 1 },
            rows: size.1 as usize * 3 / 2,
        })
    }

    /// `t` on the other GPU. Waits for the first one's copy out.
    pub fn carry(&mut self, t: &ID3D11Texture2D) -> windows::core::Result<ID3D11Texture2D> {
        let there = self.pool[self.next].clone();
        self.next = (self.next + 1) % POOL;
        // SAFETY: textures of their own devices, of one size and format; both mappings are used within their rows
        // and undone before the textures are used again.
        unsafe {
            self.from.CopyResource(&self.out, t);
            let mut a = D3D11_MAPPED_SUBRESOURCE::default();
            self.from
                .Map(&self.out, 0, D3D11_MAP_READ, 0, Some(&mut a))?;
            let mut b = D3D11_MAPPED_SUBRESOURCE::default();
            if let Err(e) = self.to.Map(&self.into, 0, D3D11_MAP_WRITE, 0, Some(&mut b)) {
                self.from.Unmap(&self.out, 0);
                return Err(e);
            }
            for y in 0..self.rows {
                std::ptr::copy_nonoverlapping(
                    a.pData.cast::<u8>().add(y * a.RowPitch as usize),
                    b.pData.cast::<u8>().add(y * b.RowPitch as usize),
                    self.row,
                );
            }
            self.to.Unmap(&self.into, 0);
            self.from.Unmap(&self.out, 0);
            self.to.CopyResource(&there, &self.into);
        }
        Ok(there)
    }
}
