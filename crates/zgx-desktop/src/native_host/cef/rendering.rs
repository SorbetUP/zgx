use cef::{Browser, ImplBrowser, ImplBrowserHost, Rect};
use std::sync::{Arc, Mutex};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use zgx_gpu::viewport::{Viewport, ViewportFrame};

/// Cap on the pending dirty-rect list; beyond it the whole frame is
/// re-uploaded instead of tracking hundreds of rects.
const MAX_PENDING_DIRTY: usize = 128;

/// One bounded CEF frame slot. New paints replace frames the renderer has
/// not consumed yet; CEF's callback buffer is copied before returning.
#[derive(Default)]
pub(super) struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// Dirty rects accumulated since the last GPU upload (clamped to the
    /// surface). Used to upload only the changed region.
    pub dirty: Vec<Rect>,
    /// Set when a full-frame upload is pending (CEF reported an empty dirty
    /// list, or the pending list overflowed its cap).
    pub dirty_full: bool,
    pub revision: u64,
    pub consumed: u64,
}

pub(super) type SharedFrame = Arc<Mutex<Frame>>;

impl Frame {
    /// Drop pixels and their allocation; the next paint must copy a full frame.
    pub(super) fn release_pixels(&mut self) -> usize {
        let owned_capacity_bytes =
            self.pixels.capacity() + self.dirty.capacity() * std::mem::size_of::<Rect>();
        self.width = 0;
        self.height = 0;
        self.pixels = Vec::new();
        self.dirty = Vec::new();
        self.dirty_full = false;
        self.consumed = self.revision;
        owned_capacity_bytes
    }

    /// Merge newly reported dirty rects into the pending set: several
    /// `OnPaint` callbacks may arrive before the renderer uploads, and each
    /// one's region must reach the GPU, so they accumulate instead of
    /// replacing each other. An empty `rects` (CEF's "everything changed")
    /// makes the pending set "full" (empty list). The list is capped: past
    /// the cap, fall back to a full upload.
    pub(super) fn note_dirty(&mut self, rects: &[Rect]) {
        if rects.is_empty() {
            // CEF's "everything changed": a full upload is pending.
            self.dirty_full = true;
            self.dirty.clear();
            return;
        }
        if self.dirty_full {
            return; // already full
        }
        self.dirty.extend_from_slice(rects);
        if self.dirty.len() >= MAX_PENDING_DIRTY {
            self.dirty.clear();
            self.dirty_full = true;
        }
    }
    /// Take the pending dirty state for a GPU upload and mark the frame
    /// consumed: the next paint starts a fresh pending set. Returns `None`
    /// when a full-frame upload is pending.
    pub(super) fn take_pending(&mut self) -> Option<Vec<Rect>> {
        self.consumed = self.revision;
        let full = std::mem::replace(&mut self.dirty_full, false);
        let rects = std::mem::take(&mut self.dirty);
        if full { None } else { Some(rects) }
    }
    /// Copy a CEF paint buffer into the staging frame. When the size is
    /// unchanged, only the dirty rects CEF reported are copied row by row,
    /// so a small damage (a blinking caret, a scroll) costs a fraction of
    /// the full-frame memcpy. A size change reallocates the staging buffer
    /// and copies everything once — detected by the dimensions themselves,
    /// not only the buffer length, since two surfaces with the same pixel
    /// count but different shape (100x50 vs 50x100) have different row
    /// layouts. An empty dirty list means the whole frame changed.
    pub(super) fn blit(&mut self, src: &[u8], width: u32, height: u32, dirty: &[Rect]) {
        let Some(length) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
        else {
            return;
        };
        if src.len() < length {
            return;
        }
        let resized = self.width != width || self.height != height;
        self.width = width;
        self.height = height;
        if resized || self.pixels.len() != length {
            self.pixels.clear();
            self.pixels.extend_from_slice(&src[..length]);
            return;
        }
        let full = Rect {
            x: 0,
            y: 0,
            width: width as i32,
            height: height as i32,
        };
        let rects = if dirty.is_empty() { &[full] } else { dirty };
        let row_bytes = width as usize * 4;
        for rect in rects {
            let x = rect.x.clamp(0, width as i32);
            let y = rect.y.clamp(0, height as i32);
            let right = (rect.x + rect.width).clamp(0, width as i32);
            let bottom = (rect.y + rect.height).clamp(0, height as i32);
            let (w, h) = (right - x, bottom - y);
            if w <= 0 || h <= 0 {
                continue;
            }
            for row in 0..h as usize {
                let offset = (y as usize + row) * row_bytes + x as usize * 4;
                let len = w as usize * 4;
                self.pixels[offset..offset + len].copy_from_slice(&src[offset..offset + len]);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct PopupFrame {
    pub frame: Frame,
    pub rect: (i32, i32, i32, i32),
    pub visible: bool,
}

pub(super) type SharedPopup = Arc<Mutex<PopupFrame>>;

/// A CEF paint clamped to the surface it is drawn into: the buffer is never
/// larger than the view (or popup) it belongs to, and its dirty rects are
/// clipped to that same bound.
pub(super) struct ClampedPaint {
    pub width: u32,
    pub height: u32,
    pub dirty_rects: Vec<Rect>,
}

/// Clamp a CEF `on_paint` buffer to `bound` (the view size for page paints,
/// the popup rect for popup paints). Returns `None` — the paint is ignored —
/// when the buffer is empty (`width`/`height` <= 0) or larger than the bound,
/// which happens while a resize is still in flight; oversized paints are
/// logged once. Dirty rects are clipped to the bound and empty ones dropped.
pub(super) fn clamp_paint(
    width: i32,
    height: i32,
    dirty_rects: &[Rect],
    bound: (i32, i32),
) -> Option<ClampedPaint> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let bound = (bound.0.max(1), bound.1.max(1));
    if width > bound.0 || height > bound.1 {
        log_oversized_paint_once(width, height, bound);
        return None;
    }
    let dirty_rects = dirty_rects
        .iter()
        .map(|rect| clamp_rect(rect, bound))
        .filter(|rect| rect.width > 0 && rect.height > 0)
        .collect();
    Some(ClampedPaint {
        width: width as u32,
        height: height as u32,
        dirty_rects,
    })
}

/// Union bounding box of the dirty rects, as `(x, y, w, h)` in frame pixels.
/// `None` (or a full-frame box) when nothing is dirty means "everything".
fn dirty_union(dirty: &[Rect], size: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
    let mut iter = dirty.iter().filter(|r| r.width > 0 && r.height > 0);
    let first = iter.next()?;
    let mut x0 = first.x.max(0);
    let mut y0 = first.y.max(0);
    let mut x1 = (first.x + first.width).min(size.0 as i32);
    let mut y1 = (first.y + first.height).min(size.1 as i32);
    for r in iter {
        x0 = x0.min(r.x.max(0));
        y0 = y0.min(r.y.max(0));
        x1 = x1.max((r.x + r.width).min(size.0 as i32));
        y1 = y1.max((r.y + r.height).min(size.1 as i32));
    }
    let (x0, y0, x1, y1) = (x0.max(0), y0.max(0), x1.max(0), y1.max(0));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Clip `rect` to `bound`, keeping it inside `[0, bound]` on both axes.
fn clamp_rect(rect: &Rect, bound: (i32, i32)) -> Rect {
    let x = rect.x.clamp(0, bound.0);
    let y = rect.y.clamp(0, bound.1);
    let right = (rect.x + rect.width).clamp(0, bound.0);
    let bottom = (rect.y + rect.height).clamp(0, bound.1);
    Rect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    }
}

fn log_oversized_paint_once(width: i32, height: i32, bound: (i32, i32)) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        eprintln!("CEF paint {width}x{height} exceeds the {bound:?} surface; ignoring it");
    }
}

/// Release only pixel allocations on hide; preserve native popup geometry
/// and visibility so a remount can request another popup paint if necessary.
pub(super) fn release_hidden_frame_buffers(
    frame: &SharedFrame,
    popup: &SharedPopup,
) -> (usize, usize) {
    let view_bytes = frame
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .release_pixels();
    let popup_bytes = popup
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .frame
        .release_pixels();
    (view_bytes, popup_bytes)
}

/// Drop a closed OSR popup's pixel allocation while preserving its last rect.
/// The rect can be reused by CEF when it reports the next popup size.
pub(super) fn hide_popup_frame(popup: &SharedPopup) {
    let mut popup = popup.lock().unwrap_or_else(|p| p.into_inner());
    popup.visible = false;
    popup.frame.release_pixels();
}

/// Copy an OSR popup frame only while that popup is still visible. A paint
/// callback queued just before `on_popup_show(false)` must not recreate the
/// CPU allocation after the close callback released it.
pub(super) fn store_popup_frame(
    popup: &SharedPopup,
    pixels: &[u8],
    width: u32,
    height: u32,
    dirty: &[Rect],
) -> bool {
    let mut popup = popup.lock().unwrap_or_else(|p| p.into_inner());
    if !popup.visible {
        return false;
    }
    popup.frame.note_dirty(dirty);
    popup.frame.blit(pixels, width, height, dirty);
    popup.frame.revision = popup.frame.revision.wrapping_add(1);
    true
}

#[cfg(test)]
fn popup_hidden(popup: &SharedPopup) -> bool {
    let popup = popup.lock().unwrap_or_else(|p| p.into_inner());
    !popup.visible
        && popup.frame.width == 0
        && popup.frame.height == 0
        && popup.frame.pixels.capacity() == 0
        && popup.frame.consumed == popup.frame.revision
}

/// Release the CPU-side copies as soon as CEF confirms that a browser is
/// closed. A viewport may briefly outlive its browser while ZGX tears down the
/// scene, so dropping only the browser handle is not enough to release these
/// potentially large allocations promptly.
pub(super) fn release_frame_buffers(frame: &SharedFrame, popup: &SharedPopup) {
    if let Ok(mut frame) = frame.lock() {
        frame.release_pixels();
    }
    if let Ok(mut popup) = popup.lock() {
        popup.frame.release_pixels();
        popup.rect = (0, 0, 0, 0);
        popup.visible = false;
    }
}

pub(super) struct Painter {
    pub frame: SharedFrame,
    pub popup: SharedPopup,
    pub visible: Rc<Cell<u32>>,
    visible_epoch: Rc<Cell<u64>>,
    size: (u32, u32),
    gpu: Option<Blit>,
    popup_gpu: Option<Blit>,
    page_size: Arc<Mutex<(i32, i32)>>,
    scale: Arc<Mutex<f32>>,
    browser: Rc<RefCell<Option<Browser>>>,
    first_frame_uploaded: bool,
    first_frame_painter_entered: bool,
    last_visible_upload_epoch: u64,
    trace_id: u64,
}

impl Painter {
    pub(super) fn new(
        frame: SharedFrame,
        popup: SharedPopup,
        page_size: Arc<Mutex<(i32, i32)>>,
        scale: Arc<Mutex<f32>>,
        browser: Rc<RefCell<Option<Browser>>>,
        visible: Rc<Cell<u32>>,
        visible_epoch: Rc<Cell<u64>>,
        trace_id: u64,
    ) -> Self {
        Self {
            frame,
            popup,
            visible,
            visible_epoch,
            size: (1024, 768),
            gpu: None,
            popup_gpu: None,
            page_size,
            scale,
            browser,
            first_frame_uploaded: false,
            first_frame_painter_entered: false,
            last_visible_upload_epoch: 0,
            trace_id,
        }
    }
}

struct Blit {
    pipeline: wgpu::RenderPipeline,
    format: wgpu::TextureFormat,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    texture: Option<(wgpu::Texture, wgpu::BindGroup, (u32, u32))>,
    /// Reused staging buffer for partial (dirty-region) uploads: resized in
    /// place instead of allocating a fresh vec per upload.
    staging: Vec<u8>,
}

impl Viewport for Painter {
    fn render(&mut self, frame: &mut ViewportFrame<'_>) {
        // A late render of an unmounted page must not reallocate caches.
        if self.visible.get() == 0 {
            self.release_cached_resources();
            let _pass = frame
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("CEF hidden page"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: frame.target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            return;
        }
        if !self.first_frame_painter_entered {
            let pending_first_frame = {
                let shared = self
                    .frame
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                (shared.width > 0 && shared.height > 0 && shared.revision != shared.consumed)
                    .then_some((shared.revision, shared.width, shared.height))
            };
            if let Some((revision, width, height)) = pending_first_frame {
                self.first_frame_painter_entered = true;
                super::cef_open_trace!(&format!(
                    "FIRST_FRAME_PAINTER_ENTRY id={} revision={revision} size={width}x{height} epoch={}",
                    self.trace_id,
                    self.visible_epoch.get(),
                ));
                super::clear_first_frame_trace_pending();
                super::clear_first_frame_pump_trace(self.trace_id);
            }
        }
        let size = (frame.size.0.max(1), frame.size.1.max(1));
        self.size = size;
        let scale = frame.scale.max(0.01);
        *self
            .scale
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = scale;
        let logical_size = (
            (size.0 as f32 / scale).round().max(1.) as i32,
            (size.1 as f32 / scale).round().max(1.) as i32,
        );
        let changed = {
            let mut page_size = self
                .page_size
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if *page_size == logical_size {
                false
            } else {
                *page_size = logical_size;
                true
            }
        };
        if changed
            && let Some(browser) = self.browser.borrow().as_ref()
            && let Some(host) = browser.host()
        {
            host.was_resized();
        }
        let blit = match &mut self.gpu {
            Some(blit) if blit.format == frame.format => blit,
            _ => self.gpu.insert(Blit::new(frame.device, frame.format)),
        };
        let mut shared = self
            .frame
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let source_size = (shared.width, shared.height);
        if source_size.0 > 0 && source_size.1 > 0 && shared.revision != shared.consumed {
            let first_upload = !self.first_frame_uploaded;
            if first_upload {
                super::cef_open_trace!(&format!(
                    "FIRST_FRAME_GPU_UPLOAD_BEGIN id={} size={}x{}",
                    self.trace_id, source_size.0, source_size.1
                ));
            }
            let fresh = blit
                .texture
                .as_ref()
                .is_none_or(|(_, _, at)| *at != source_size);
            // Take the pending dirty rects now: they are consumed by this
            // upload (or dropped if there is no texture), and the next paint
            // starts a fresh pending set.
            let pending = shared.take_pending();
            if fresh {
                let texture = frame.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("CEF page BGRA"),
                    size: wgpu::Extent3d {
                        width: source_size.0,
                        height: source_size.1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                let view = texture.create_view(&Default::default());
                let bind = frame.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("CEF page BGRA"),
                    layout: &blit.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&blit.sampler),
                        },
                    ],
                });
                blit.texture = Some((texture, bind, source_size));
            }
            // A freshly created texture is uninitialized: always upload the
            // whole frame into it, never a dirty region of it.
            let region = if fresh {
                None
            } else {
                pending
                    .as_deref()
                    .and_then(|rects| dirty_union(rects, source_size))
            };
            let Blit {
                texture, staging, ..
            } = blit;
            if let Some((texture, _, _)) = texture {
                // CEF returns tightly packed premultiplied BGRA pixels.
                // Upload only the dirty region when it is much smaller than
                // the whole frame: write_texture needs a 256-byte-aligned row
                // pitch, so the region is staged into a pitched buffer.
                let full = source_size.0 as u64 * source_size.1 as u64;
                let region_area = region.map_or(full, |r| r.2 as u64 * r.3 as u64);
                if let Some((rx, ry, rw, rh)) = region.filter(|_| region_area * 10 < full * 6) {
                    let pitch = (rw as usize * 4 + 255) & !255;
                    staging.clear();
                    staging.resize(pitch * rh as usize, 0);
                    for row in 0..rh as usize {
                        let src = ((ry as usize + row) * source_size.0 as usize + rx as usize) * 4;
                        let dst = row * pitch;
                        staging[dst..dst + rw as usize * 4]
                            .copy_from_slice(&shared.pixels[src..src + rw as usize * 4]);
                    }
                    frame.queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x: rx, y: ry, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        staging,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(pitch as u32),
                            rows_per_image: Some(rh),
                        },
                        wgpu::Extent3d {
                            width: rw,
                            height: rh,
                            depth_or_array_layers: 1,
                        },
                    );
                } else {
                    frame.queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        &shared.pixels,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(source_size.0 * 4),
                            rows_per_image: Some(source_size.1),
                        },
                        wgpu::Extent3d {
                            width: source_size.0,
                            height: source_size.1,
                            depth_or_array_layers: 1,
                        },
                    );
                }
                if !self.first_frame_uploaded {
                    self.first_frame_uploaded = true;
                    super::cef_open_trace!(&format!(
                        "FIRST_FRAME_GPU_UPLOAD_RECORDED id={}",
                        self.trace_id
                    ));
                }
            }
            // `take_pending` already marked the frame consumed.
            let visible_epoch = self.visible_epoch.get();
            if self.visible.get() > 0 && visible_epoch > self.last_visible_upload_epoch {
                self.last_visible_upload_epoch = visible_epoch;
                super::cef_open_trace!(&format!(
                    "FRAME_AFTER_VISIBLE_UPLOAD id={} epoch={} revision={} size={}x{}",
                    self.trace_id, visible_epoch, shared.revision, source_size.0, source_size.1
                ));
            }
        }
        drop(shared);
        let mut popup = self
            .popup
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let popup_visible = popup.visible
            && popup.rect.2 > 0
            && popup.rect.3 > 0
            && popup.frame.width > 0
            && popup.frame.height > 0;
        let popup_size = (popup.frame.width, popup.frame.height);
        if popup_visible {
            let popup_blit = match &mut self.popup_gpu {
                Some(blit) if blit.format == frame.format => blit,
                _ => self.popup_gpu.insert(Blit::new(frame.device, frame.format)),
            };
            if popup.frame.revision != popup.frame.consumed {
                let fresh = popup_blit
                    .texture
                    .as_ref()
                    .is_none_or(|(_, _, at)| *at != popup_size);
                if fresh {
                    let texture = frame.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("CEF popup BGRA"),
                        size: wgpu::Extent3d {
                            width: popup_size.0,
                            height: popup_size.1,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Bgra8Unorm,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    });
                    let view = texture.create_view(&Default::default());
                    let bind = frame.device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("CEF popup BGRA"),
                        layout: &popup_blit.layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(&popup_blit.sampler),
                            },
                        ],
                    });
                    popup_blit.texture = Some((texture, bind, popup_size));
                }
                if let Some((texture, _, _)) = &popup_blit.texture {
                    frame.queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        &popup.frame.pixels,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(popup_size.0 * 4),
                            rows_per_image: Some(popup_size.1),
                        },
                        wgpu::Extent3d {
                            width: popup_size.0,
                            height: popup_size.1,
                            depth_or_array_layers: 1,
                        },
                    );
                }
                popup.frame.consumed = popup.frame.revision;
            }
        } else {
            // Dropdown surfaces are short lived; do not retain a GPU texture
            // or its staging capacity after CEF closes the popup.
            if self.popup_gpu.is_some() {
                #[cfg(debug_assertions)]
                {
                    let (texture_bytes, staging_bytes) = blit_cache_bytes(&self.popup_gpu);
                    super::cef_open_trace!(&format!(
                        "CEF_POPUP_GPU_CACHE_RELEASE id={} texture_est_bytes={} staging_capacity_bytes={}",
                        self.trace_id, texture_bytes, staging_bytes
                    ));
                }
                self.popup_gpu = None;
            }
        }
        let popup_rect = popup.rect;
        drop(popup);
        let popup_bind = self.popup_gpu.as_ref().and_then(|blit| {
            blit.texture
                .as_ref()
                .map(|(_, bind, _)| (&blit.pipeline, bind))
        });
        let mut pass = frame
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("CEF page"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: frame.target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        if let Some((_, bind, _)) = &blit.texture {
            pass.set_pipeline(&blit.pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
        if popup_visible && let Some((pipeline, bind)) = popup_bind {
            let scale = scale.max(0.01);
            let x = (popup_rect.0 as f32 * scale).max(0.0);
            let y = (popup_rect.1 as f32 * scale).max(0.0);
            let width = (popup_rect.2 as f32 * scale).max(1.0);
            let height = (popup_rect.3 as f32 * scale).max(1.0);
            pass.set_viewport(x, y, width, height, 0.0, 1.0);
            pass.set_scissor_rect(
                x.floor() as u32,
                y.floor() as u32,
                width.ceil() as u32,
                height.ceil() as u32,
            );
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
    }

    fn release_cached_resources(&mut self) {
        // Drop painter-owned textures, bind groups and staging capacity.
        // wgpu retains any resources still in flight until safe to free.
        #[cfg(debug_assertions)]
        {
            let (view_texture, view_staging) = blit_cache_bytes(&self.gpu);
            let (popup_texture, popup_staging) = blit_cache_bytes(&self.popup_gpu);
            super::cef_open_trace!(&format!(
                "CEF_GPU_CACHE_RELEASE id={} view_texture_est_bytes={} view_staging_capacity_bytes={} popup_texture_est_bytes={} popup_staging_capacity_bytes={}",
                self.trace_id, view_texture, view_staging, popup_texture, popup_staging
            ));
        }
        self.gpu = None;
        self.popup_gpu = None;
    }

    fn device_changed(&mut self) {
        self.gpu = None;
        self.popup_gpu = None;
        {
            let mut frame = self
                .frame
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            frame.consumed = frame.revision.wrapping_sub(1);
            // Full re-upload into the recreated texture.
            frame.dirty.clear();
            frame.dirty_full = true;
        }
        {
            let mut popup = self
                .popup
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            popup.frame.consumed = popup.frame.revision.wrapping_sub(1);
            popup.frame.dirty.clear();
            popup.frame.dirty_full = true;
        }
    }
}

#[cfg(debug_assertions)]
fn blit_cache_bytes(blit: &Option<Blit>) -> (u64, usize) {
    let Some(blit) = blit else {
        return (0, 0);
    };
    let texture_bytes = blit
        .texture
        .as_ref()
        .map(|(_, _, (width, height))| u64::from(*width) * u64::from(*height) * 4)
        .unwrap_or(0);
    (texture_bytes, blit.staging.capacity())
}

impl Blit {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("CEF page"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("CEF page"),
            source: wgpu::ShaderSource::Wgsl(r#"
                @group(0) @binding(0) var page: texture_2d<f32>;
                @group(0) @binding(1) var linear: sampler;
                struct Out { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> }
                @vertex fn vertex(@builtin(vertex_index) i: u32) -> Out {
                    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
                    return Out(vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0), uv);
                }
                @fragment fn fragment(in: Out) -> @location(0) vec4<f32> { return textureSample(page, linear, in.uv); }
            "#.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("CEF page"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("CEF page"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("CEF page"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            format,
            layout,
            sampler,
            texture: None,
            staging: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn released_frame_rebuilds_every_pixel_even_on_partial_damage() {
        let mut frame = Frame::default();
        frame.blit(&[7; 16], 2, 2, &[]);
        frame.revision = 8;
        frame.release_pixels();
        assert_eq!(frame.pixels.capacity(), 0);
        assert_eq!(frame.dirty.capacity(), 0);
        assert_eq!(frame.consumed, 8);
        let dirty = [Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }];
        frame.note_dirty(&dirty);
        frame.blit(&[9; 16], 2, 2, &dirty);
        assert_eq!(frame.pixels, vec![9; 16]);
    }

    #[test]
    fn paints_are_clamped_to_the_surface_and_oversized_ones_dropped() {
        let bound = (100, 80);
        let paint = clamp_paint(
            100,
            80,
            &[
                Rect {
                    x: 90,
                    y: 70,
                    width: 20,
                    height: 20,
                },
                Rect {
                    x: -5,
                    y: -5,
                    width: 10,
                    height: 10,
                },
                Rect {
                    x: 40,
                    y: 40,
                    width: 0,
                    height: 8,
                },
            ],
            bound,
        )
        .expect("a view-sized paint is accepted");
        assert_eq!((paint.width, paint.height), (100, 80));
        let rects: Vec<(i32, i32, i32, i32)> = paint
            .dirty_rects
            .iter()
            .map(|rect| (rect.x, rect.y, rect.width, rect.height))
            .collect();
        assert_eq!(rects, [(90, 70, 10, 10), (0, 0, 5, 5)]);

        // Empty and negative buffers are ignored silently.
        assert!(clamp_paint(0, 80, &[], bound).is_none());
        assert!(clamp_paint(100, 0, &[], bound).is_none());
        assert!(clamp_paint(-3, -4, &[], bound).is_none());
        // Buffers larger than the surface are ignored (logged once).
        assert!(clamp_paint(101, 80, &[], bound).is_none());
        assert!(clamp_paint(100, 81, &[], bound).is_none());
        // A degenerate surface still clamps to at least 1x1.
        let paint = clamp_paint(1, 1, &[], (0, 0)).expect("1x1 paint fits a degenerate surface");
        assert_eq!((paint.width, paint.height), (1, 1));
        assert!(clamp_paint(2, 1, &[], (0, 0)).is_none());
        // Smaller buffers pass through untouched, with no dirty rects.
        let paint = clamp_paint(50, 40, &[], bound).expect("smaller paint fits");
        assert_eq!((paint.width, paint.height), (50, 40));
        assert!(paint.dirty_rects.is_empty());
    }

    #[test]
    fn closing_browser_releases_view_and_popup_cpu_frames() {
        let frame = Arc::new(Mutex::new(Frame {
            width: 32,
            height: 32,
            pixels: vec![255; 32 * 32 * 4],
            revision: 4,
            consumed: 3,
            dirty: Vec::new(),
            dirty_full: false,
        }));
        let popup = Arc::new(Mutex::new(PopupFrame {
            frame: Frame {
                width: 8,
                height: 8,
                pixels: vec![127; 8 * 8 * 4],
                revision: 2,
                consumed: 1,
                dirty: Vec::new(),
                dirty_full: false,
            },
            rect: (10, 12, 8, 8),
            visible: true,
        }));

        release_frame_buffers(&frame, &popup);

        let frame = frame.lock().unwrap();
        assert_eq!((frame.width, frame.height), (0, 0));
        assert!(frame.pixels.is_empty());
        assert_eq!(frame.pixels.capacity(), 0);
        assert_eq!(frame.consumed, frame.revision);

        let popup = popup.lock().unwrap();
        assert_eq!((popup.frame.width, popup.frame.height), (0, 0));
        assert!(popup.frame.pixels.is_empty());
        assert_eq!(popup.frame.pixels.capacity(), 0);
        assert_eq!(popup.rect, (0, 0, 0, 0));
        assert!(!popup.visible);
        assert_eq!(popup.frame.consumed, popup.frame.revision);
    }

    #[test]
    fn hiding_releases_frame_allocations_but_keeps_popup_state_for_remount() {
        let frame = Arc::new(Mutex::new(Frame {
            width: 2,
            height: 2,
            pixels: vec![7; 16],
            dirty: vec![Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }],
            dirty_full: false,
            revision: 3,
            consumed: 2,
        }));
        let popup = Arc::new(Mutex::new(PopupFrame {
            frame: Frame {
                width: 1,
                height: 1,
                pixels: vec![9; 4],
                dirty: Vec::new(),
                dirty_full: false,
                revision: 5,
                consumed: 4,
            },
            rect: (3, 4, 1, 1),
            visible: true,
        }));

        let view_capacity_bytes = {
            let frame = frame.lock().unwrap();
            frame.pixels.capacity() + frame.dirty.capacity() * std::mem::size_of::<Rect>()
        };
        let popup_capacity_bytes = {
            let popup = popup.lock().unwrap();
            popup.frame.pixels.capacity()
                + popup.frame.dirty.capacity() * std::mem::size_of::<Rect>()
        };
        assert_eq!(
            release_hidden_frame_buffers(&frame, &popup),
            (view_capacity_bytes, popup_capacity_bytes)
        );

        let frame = frame.lock().unwrap();
        assert_eq!((frame.width, frame.height), (0, 0));
        assert_eq!(frame.pixels.capacity(), 0);
        assert_eq!(frame.dirty.capacity(), 0);
        assert_eq!(frame.consumed, frame.revision);
        drop(frame);
        let popup = popup.lock().unwrap();
        assert_eq!(popup.frame.pixels.capacity(), 0);
        assert_eq!(popup.rect, (3, 4, 1, 1));
        assert!(popup.visible);
    }

    #[test]
    fn closing_popup_releases_cpu_pixels_and_reopen_requires_a_full_frame() {
        let popup = Arc::new(Mutex::new(PopupFrame {
            frame: Frame {
                width: 2,
                height: 2,
                pixels: vec![9; 16],
                dirty: vec![Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }],
                dirty_full: false,
                revision: 4,
                consumed: 3,
            },
            rect: (12, 34, 2, 2),
            visible: true,
        }));

        hide_popup_frame(&popup);
        assert!(popup_hidden(&popup));
        assert!(!store_popup_frame(
            &popup,
            &[9; 16],
            2,
            2,
            &[Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            }],
        ));
        assert!(
            popup_hidden(&popup),
            "late paints must not reallocate a hidden popup"
        );
        {
            let popup = popup.lock().unwrap();
            assert_eq!(popup.rect, (12, 34, 2, 2));
        }

        let pixels = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        {
            let mut popup = popup.lock().unwrap();
            popup.visible = true;
        }
        assert!(store_popup_frame(&popup, &pixels, 2, 2, &[]));
        {
            let popup = popup.lock().unwrap();
            assert_eq!(popup.frame.pixels, pixels);
            assert!(popup.frame.dirty_full);
            assert_ne!(popup.frame.revision, popup.frame.consumed);
        }
    }

    #[test]
    fn dirty_union_boxes_and_clips_the_changed_region() {
        let rect = |x, y, w, h| Rect {
            x,
            y,
            width: w,
            height: h,
        };
        assert_eq!(dirty_union(&[], (100, 100)), None);
        assert_eq!(
            dirty_union(&[rect(10, 10, 5, 5), rect(20, 20, 5, 5)], (100, 100)),
            Some((10, 10, 15, 15))
        );
        // Clipped to the frame bounds.
        assert_eq!(
            dirty_union(&[rect(90, 90, 50, 50)], (100, 100)),
            Some((90, 90, 10, 10))
        );
        // Empty rects are ignored.
        assert_eq!(
            dirty_union(&[rect(0, 0, 0, 0), rect(5, 5, 4, 4)], (100, 100)),
            Some((5, 5, 4, 4))
        );
    }

    #[test]
    fn painter_composes_cef_bgra_pixels_into_the_zgx_target() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: None,
        }))
        .expect("a headless wgpu adapter is required for the CEF painter pixel test");
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("CEF painter pixel test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults(),
            ..Default::default()
        }))
        .expect("request test device");

        // Two rows of CEF BGRA pixels: red/green, then blue/white.
        let source = Arc::new(Mutex::new(Frame {
            width: 2,
            height: 2,
            pixels: vec![
                0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255,
            ],
            revision: 1,
            consumed: 1,
            dirty: Vec::new(),
            dirty_full: false,
        }));
        let popup = Arc::new(Mutex::new(PopupFrame {
            frame: Frame {
                width: 1,
                height: 1,
                pixels: vec![0, 0, 255, 255],
                revision: 1,
                consumed: 1,
                dirty: Vec::new(),
                dirty_full: false,
            },
            rect: (1, 0, 1, 1),
            visible: true,
        }));
        let mut painter = Painter::new(
            source,
            popup,
            Arc::new(Mutex::new((2, 2))),
            Arc::new(Mutex::new(1.)),
            Rc::new(RefCell::new(None)),
            Rc::new(Cell::new(1)),
            Rc::new(Cell::new(0)),
            0,
        );
        // Simulate device loss after the current page and popup frames were
        // already consumed. They must be re-uploaded without a new CEF paint.
        painter.device_changed();
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("CEF painter readback target"),
            size: wgpu::Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&Default::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("CEF painter pixel test"),
        });
        painter.render(&mut ViewportFrame::new(
            &device,
            &queue,
            &mut encoder,
            &target_view,
            wgpu::TextureFormat::Rgba8Unorm,
            (2, 2),
            1.,
        ));

        // wgpu copy rows must be 256-byte aligned, even for this tiny target.
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("CEF painter pixel readback"),
            size: 512,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(2),
                },
            },
            wgpu::Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);

        let (sent, received) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sent.send(result);
            });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("wait for GPU readback");
        received
            .recv()
            .expect("readback callback")
            .expect("map readback");
        let mapped = readback.slice(..).get_mapped_range();
        let pixels = [
            &mapped[0..4],
            &mapped[4..8],
            &mapped[256..260],
            &mapped[260..264],
        ];
        assert_eq!(pixels[0], [255, 0, 0, 255], "top-left CEF pixel");
        assert_eq!(
            pixels[1],
            [255, 0, 0, 255],
            "popup overlays top-right pixel"
        );
        assert_eq!(pixels[2], [0, 0, 255, 255], "bottom-left CEF pixel");
        assert_eq!(pixels[3], [255, 255, 255, 255], "bottom-right CEF pixel");
    }
}

#[cfg(test)]
mod frame_dirty_tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect {
            x,
            y,
            width: w,
            height: h,
        }
    }

    /// Two OnPaint callbacks before one GPU render: both regions must stay
    /// pending (the old `clone_from` dropped the first one, leaving a stale
    /// area on the GPU texture).
    #[test]
    fn dirty_rects_accumulate_across_paints_until_consumed() {
        let mut frame = Frame::default();
        frame.revision = 1;
        frame.note_dirty(&[rect(0, 0, 10, 10)]);
        frame.note_dirty(&[rect(50, 50, 10, 10)]);
        assert_eq!(frame.dirty.len(), 2);
        assert!(!frame.dirty_full);
        // The renderer consumes the frame: pending set resets.
        let pending = frame.take_pending();
        assert_eq!(pending.as_ref().map(Vec::len), Some(2));
        assert!(frame.dirty.is_empty());
        assert!(!frame.dirty_full);
        assert_eq!(frame.consumed, frame.revision);
        // Next paint starts fresh.
        frame.note_dirty(&[rect(20, 20, 5, 5)]);
        assert_eq!(frame.dirty.len(), 1);
    }

    /// A full-frame paint (empty dirty list) resets the pending set to
    /// "everything", and a full pending set is not narrowed by later rects.
    #[test]
    fn full_paint_means_whole_frame_and_stays_full() {
        let mut frame = Frame::default();
        frame.note_dirty(&[rect(0, 0, 10, 10)]);
        frame.note_dirty(&[]); // CEF: whole frame changed
        assert!(frame.dirty_full, "full-frame paint sets the full flag");
        assert!(frame.dirty.is_empty());
        frame.note_dirty(&[rect(5, 5, 5, 5)]);
        assert!(frame.dirty_full, "still full, not narrowed");
        assert!(
            frame.take_pending().is_none(),
            "None = upload the whole frame"
        );
    }

    /// Past the cap, fall back to a full upload instead of a huge rect list.
    #[test]
    fn pending_dirty_list_is_capped_to_full_upload() {
        let mut frame = Frame::default();
        for i in 0..(MAX_PENDING_DIRTY + 10) {
            frame.note_dirty(&[rect(i as i32, 0, 1, 1)]);
        }
        assert!(frame.dirty_full, "capped pending set collapses to full");
        assert!(frame.take_pending().is_none());
    }

    /// Same pixel count, different shape (100x50 -> 50x100): the row layout
    /// changes, so the blit must copy everything, not just dirty rows into a
    /// buffer of the same length.
    #[test]
    fn blit_full_copies_when_shape_changes_with_same_pixel_count() {
        let mut frame = Frame::default();
        let w1 = 100u32;
        let h1 = 50u32;
        let src1 = vec![7u8; (w1 * h1 * 4) as usize];
        frame.blit(&src1, w1, h1, &[]);
        assert_eq!(frame.pixels, src1);
        // Rotate the surface: same pixel count, different width/height.
        let w2 = 50u32;
        let h2 = 100u32;
        let src2 = vec![9u8; (w2 * h2 * 4) as usize];
        frame.blit(&src2, w2, h2, &[rect(0, 0, 5, 5)]); // small dirty on purpose
        assert_eq!(frame.width, w2);
        assert_eq!(frame.height, h2);
        assert_eq!(
            frame.pixels, src2,
            "shape change must trigger a full copy even with identical pixel count"
        );
    }

    /// Unchanged shape: only the dirty rows are copied.
    #[test]
    fn blit_copies_only_dirty_rows_when_shape_is_unchanged() {
        let mut frame = Frame::default();
        let (w, h) = (10u32, 10u32);
        frame.blit(&vec![1u8; (w * h * 4) as usize], w, h, &[]);
        let mut src = vec![2u8; (w * h * 4) as usize];
        // dirty row 3 only, first 4 pixels
        for i in 0..16 {
            src[3 * w as usize * 4 + i] = 9;
        }
        frame.blit(&src, w, h, &[rect(0, 3, 4, 1)]);
        for row in 0..h as usize {
            for byte in 0..(w as usize * 4) {
                let idx = row * w as usize * 4 + byte;
                // Only the dirty region is copied; the rest keeps the
                // previous frame's pixels (1).
                let expected = if row == 3 && byte < 16 { 9 } else { 1 };
                assert_eq!(
                    frame.pixels[idx], expected,
                    "pixel at row {row} byte {byte}"
                );
            }
        }
    }
}
