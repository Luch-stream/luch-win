//! Whether a monitor is in HDR now, and how bright its SDR white is.

use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{IDXGIOutput, IDXGIOutput6};

/// Nits of SDR white where Windows does not say: ITU-R BT.2408's.
pub const WHITE: f32 = 203.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Light {
    pub hdr: bool,
    pub white: f32,
}

impl Light {
    pub fn of(output: &IDXGIOutput) -> Light {
        // SAFETY: COM calls on a valid output, out-structs are owned values.
        let d = unsafe { output.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()) };
        match d {
            Ok(d) if d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 => Light {
                hdr: true,
                white: white(&d.DeviceName).unwrap_or(WHITE),
            },
            _ => Light {
                hdr: false,
                white: WHITE,
            },
        }
    }
}

/// The SDR white of the monitor Windows calls `name` (`\\.\DISPLAY1`), as the person set it.
fn white(name: &[u16; 32]) -> Option<f32> {
    let (mut np, mut nm) = (0u32, 0u32);
    // SAFETY: documented calls with arrays of the sizes Windows asked for; each request's header names its size.
    unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm)
            .ok()
            .ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        )
        .ok()
        .ok()?;
        for p in &paths[..np as usize] {
            let mut n = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: p.sourceInfo.adapterId,
                    id: p.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut n.header) != 0 || n.viewGdiDeviceName != *name {
                continue;
            }
            let mut w = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut w.header) == 0 && w.SDRWhiteLevel > 0 {
                return Some(w.SDRWhiteLevel as f32 * 80.0 / 1000.0);
            }
        }
    }
    None
}
