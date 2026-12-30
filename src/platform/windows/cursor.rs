//! DDA pointer shapes. Only cursor-sized data is uploaded; desktop pixels stay on GPU.
use anyhow::{Context, Result, ensure};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use windows::Win32::{
    Foundation::POINT,
    Graphics::{
        Direct3D11::*,
        Dxgi::{Common::*, *},
    },
};

static NEXT_SHAPE_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) struct CursorShape {
    id: u64,
    width: u32,
    height: u32,
    kind: u32,
    rgba: Vec<u8>,
}

impl CursorShape {
    fn create_srv(&self, device: &ID3D11Device) -> Result<ID3D11ShaderResourceView> {
        unsafe {
            let mut texture = None;
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: self.width,
                    Height: self.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_IMMUTABLE,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                },
                Some(&D3D11_SUBRESOURCE_DATA {
                    pSysMem: self.rgba.as_ptr().cast(),
                    SysMemPitch: self.width * 4,
                    SysMemSlicePitch: 0,
                }),
                Some(&mut texture),
            )?;
            let mut view = None;
            device.CreateShaderResourceView(
                &texture.context("光标纹理未创建")?,
                None,
                Some(&mut view),
            )?;
            view.context("光标视图未创建")
        }
    }
}

#[derive(Clone)]
pub(crate) struct CursorOverlay {
    shape: Arc<CursorShape>,
    metadata: [f32; 8],
}

/// Per-D3D11-device cache of the uploaded DDA cursor texture, so the async
/// encode thread can composite cursors on its own device without cross-device
/// SRVs or rebuilding the encoder when toggling `cursor_capture`.
#[derive(Default)]
pub(crate) struct OverlayCache {
    cached: Option<(u64, ID3D11ShaderResourceView)>,
}

impl OverlayCache {
    pub(crate) fn resolve(
        &mut self,
        device: &ID3D11Device,
        overlay: Option<&CursorOverlay>,
    ) -> Result<Option<(ID3D11ShaderResourceView, [f32; 8])>> {
        let Some(overlay) = overlay else {
            return Ok(None);
        };
        let view = match &self.cached {
            Some((id, view)) if *id == overlay.shape.id => view.clone(),
            _ => {
                let view = overlay.shape.create_srv(device)?;
                self.cached = Some((overlay.shape.id, view.clone()));
                view
            }
        };
        Ok(Some((view, overlay.metadata)))
    }
}

#[derive(Default)]
pub(super) struct Cursor {
    shape: Option<Arc<CursorShape>>,
    cache: OverlayCache,
    position: POINT,
    visible: bool,
}
impl Cursor {
    pub fn update(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        frame: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<()> {
        if frame.LastMouseUpdateTime != 0 {
            // DDA supplies the shape's top-left, not GetCursorPos's hotspot.
            self.position = frame.PointerPosition.Position;
            self.visible = frame.PointerPosition.Visible.as_bool();
        }
        if frame.PointerShapeBufferSize == 0 {
            return Ok(());
        }
        ensure!(
            frame.PointerShapeBufferSize <= 4 * 1024 * 1024,
            "光标形状过大"
        );
        let mut raw = vec![0u8; frame.PointerShapeBufferSize as usize];
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut required = 0;
        unsafe {
            duplication.GetFramePointerShape(
                raw.len() as u32,
                raw.as_mut_ptr().cast(),
                &mut required,
                &mut info,
            )?;
        }
        ensure!(required as usize <= raw.len(), "光标缓冲区不足");
        ensure!(
            matches!(info.Type, 1 | 2 | 4)
                && info.Width > 0
                && info.Width <= 1024
                && info.Height > 0
                && info.Height <= 2048,
            "不支持的光标形状"
        );
        let mono = info.Type == 1;
        ensure!(!mono || info.Height % 2 == 0, "单色光标掩码尺寸无效");
        let height = if mono { info.Height / 2 } else { info.Height };
        ensure!(height <= 1024, "光标高度过大");
        let row = if mono {
            info.Width.div_ceil(8)
        } else {
            info.Width * 4
        };
        ensure!(
            info.Pitch >= row
                && u64::from(info.Pitch) * u64::from(info.Height) <= u64::from(required),
            "光标行跨度无效"
        );
        let mut rgba = vec![0u8; info.Width as usize * height as usize * 4];
        for y in 0..height as usize {
            for x in 0..info.Width as usize {
                let at = (y * info.Width as usize + x) * 4;
                if mono {
                    let bit = 0x80 >> (x % 8);
                    rgba[at] = if raw[y * info.Pitch as usize + x / 8] & bit != 0 {
                        255
                    } else {
                        0
                    };
                    rgba[at + 1] =
                        if raw[(y + height as usize) * info.Pitch as usize + x / 8] & bit != 0 {
                            255
                        } else {
                            0
                        };
                    rgba[at + 3] = 255;
                } else {
                    let source = y * info.Pitch as usize + x * 4;
                    rgba[at..at + 4].copy_from_slice(&[
                        raw[source + 2],
                        raw[source + 1],
                        raw[source],
                        raw[source + 3],
                    ]);
                }
            }
        }
        let id = NEXT_SHAPE_ID.fetch_add(1, Ordering::Relaxed);
        self.shape = Some(Arc::new(CursorShape {
            id,
            width: info.Width,
            height,
            kind: info.Type,
            rgba,
        }));
        Ok(())
    }

    pub fn overlay(&self, screen_width: u32, screen_height: u32) -> Option<CursorOverlay> {
        if !self.visible {
            return None;
        }
        let shape = self.shape.as_ref()?.clone();
        let metadata = [
            self.position.x as f32,
            self.position.y as f32,
            shape.width as f32,
            shape.height as f32,
            screen_width as f32,
            screen_height as f32,
            shape.kind as f32,
            1.0,
        ];
        Some(CursorOverlay { shape, metadata })
    }

    pub fn render(
        &mut self,
        device: &ID3D11Device,
        screen_width: u32,
        screen_height: u32,
    ) -> Result<Option<(ID3D11ShaderResourceView, [f32; 8])>> {
        let overlay = self.overlay(screen_width, screen_height);
        self.cache.resolve(device, overlay.as_ref())
    }
}
