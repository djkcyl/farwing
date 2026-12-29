//! DRM display discovery and VLD surfaces.
use std::ffi::CStr;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::{Arc, LazyLock, atomic::AtomicBool};

use farwing_libva_sys::*;

use super::output::{VisibleRect, pack_planes};
use super::{DecodeError, Frame, abi, check_cancel};
use crate::media::{VideoCodec, geometry::fits_within};

pub(super) const H264: [VAProfile::Type; 4] = [
    VAProfile::VAProfileH264High,
    VAProfile::VAProfileH264Main,
    VAProfile::VAProfileH264ConstrainedBaseline,
    VAProfile::VAProfileH264Baseline,
];
pub(super) const HEVC: [VAProfile::Type; 1] = [VAProfile::VAProfileHEVCMain];
pub(super) const AV1: [VAProfile::Type; 1] = [VAProfile::VAProfileAV1Profile0];

// Keep the same 4K surface budget as H.264, including coded padding.
const CODED_LIMIT: (u32, u32) = (4096, 2304);
const DEFAULT_LIMIT: (u32, u32) = (1920, 1088);

struct Api {
    va: LibVa,
    drm: LibVaDrm,
}

struct Display {
    api: Arc<Api>,
    raw: VADisplay,
    _node: File,
}

// SAFETY: VA-API's multithreading contract permits sharing VADisplay. A Pool
// owns its own context, surfaces and image; only its owning decoder mutates
// them. Display keeps both libraries and the DRM file open until termination.
unsafe impl Send for Display {}
unsafe impl Sync for Display {}

impl Display {
    fn open(api: Arc<Api>, path: &Path) -> Option<Self> {
        let file = File::options().read(true).write(true).open(path).ok()?;
        // SAFETY: DRM receives a valid fd retained in Display.
        let raw = unsafe { api.drm.vaGetDisplayDRM(file.as_raw_fd()) };
        if raw.is_null() {
            return None;
        }
        let display = Self {
            api,
            raw,
            _node: file,
        };
        let (mut major, mut minor) = (0, 0);
        // SAFETY: raw is a display from vaGetDisplayDRM; both outputs are writable.
        let status = unsafe { display.api.va.vaInitialize(raw, &mut major, &mut minor) };
        display.check(status, "initialize").ok()?;
        Some(display)
    }

    fn check(&self, status: VAStatus, stage: &'static str) -> Result<(), DecodeError> {
        if status as u32 == VA_STATUS_SUCCESS {
            return Ok(());
        }
        // SAFETY: libva owns and guarantees a static NUL-terminated error string.
        let error = unsafe { CStr::from_ptr(self.api.va.vaErrorStr(status)) };
        tracing::debug!(stage, status, error = %error.to_string_lossy(), "VA-API operation failed");
        Err(DecodeError::HardwareFailure)
    }

    fn profiles(&self) -> Option<Vec<VAProfile::Type>> {
        // SAFETY: raw has been initialized and is alive.
        let capacity = usize::try_from(unsafe { self.api.va.vaMaxNumProfiles(self.raw) }).ok()?;
        let mut profiles = vec![0; capacity];
        let mut count = 0;
        // SAFETY: profiles holds vaMaxNumProfiles writable entries as specified.
        let status = unsafe {
            self.api
                .va
                .vaQueryConfigProfiles(self.raw, profiles.as_mut_ptr(), &mut count)
        };
        self.check(status, "query_profiles").ok()?;
        profiles.truncate(usize::try_from(count).ok()?);
        Some(profiles)
    }

    fn nv12(&self) -> Option<VAImageFormat> {
        // SAFETY: raw has been initialized and is alive.
        let capacity =
            usize::try_from(unsafe { self.api.va.vaMaxNumImageFormats(self.raw) }).ok()?;
        let mut formats = vec![VAImageFormat::default(); capacity];
        let mut count = 0;
        // SAFETY: formats holds vaMaxNumImageFormats writable entries as specified.
        let status = unsafe {
            self.api
                .va
                .vaQueryImageFormats(self.raw, formats.as_mut_ptr(), &mut count)
        };
        self.check(status, "query_image_formats").ok()?;
        formats.truncate(usize::try_from(count).ok()?);
        formats
            .into_iter()
            .find(|format| format.fourcc == VA_FOURCC_NV12)
    }

    fn limits(&self, profile: VAProfile::Type) -> Option<(u32, u32)> {
        use VAConfigAttribType::*;
        let mut attributes = [
            VAConfigAttribRTFormat,
            VAConfigAttribMaxPictureWidth,
            VAConfigAttribMaxPictureHeight,
        ]
        .map(|type_| VAConfigAttrib {
            type_,
            value: VA_ATTRIB_NOT_SUPPORTED,
        });
        // SAFETY: attributes contains the requested number of writable entries.
        let status = unsafe {
            self.api.va.vaGetConfigAttributes(
                self.raw,
                profile,
                VAEntrypoint::VAEntrypointVLD,
                attributes.as_mut_ptr(),
                attributes.len() as i32,
            )
        };
        self.check(status, "query_decode_limits").ok()?;
        let [format, width, height] = attributes.map(|attribute| attribute.value);
        if format & VA_RT_FORMAT_YUV420 == 0 {
            return None;
        }
        let reported = |limit| !matches!(limit, 0 | VA_ATTRIB_NOT_SUPPORTED);
        let policy = if reported(width) && reported(height) {
            CODED_LIMIT
        } else {
            DEFAULT_LIMIT
        };
        // The capability is orientation-independent, so either hardware
        // axis must cover the long edge of the advertised rectangle.
        let axis = [width, height]
            .into_iter()
            .filter(|limit| reported(*limit))
            .fold(policy.0, u32::min)
            & !15;
        Some((axis, axis.min(policy.1)))
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: this is the last owner of this display and its DRM file.
        unsafe { self.api.va.vaTerminate(self.raw) };
    }
}

struct Capability {
    display: Arc<Display>,
    profile: VAProfile::Type,
    nv12: VAImageFormat,
    max_size: (u32, u32),
}

static CAPABILITIES: LazyLock<Vec<Capability>> = LazyLock::new(discover);

fn discover() -> Vec<Capability> {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b"renderD"))
        .map(|entry| entry.path())
        .collect();
    if paths.is_empty() {
        return Vec::new();
    }
    paths.sort_unstable();
    // SAFETY: the generated signatures match the versioned libva ABI. Both
    // libraries remain loaded for all displays and the resources they own.
    let (va, drm) = match unsafe {
        LibVa::new("libva.so.2").and_then(|va| LibVaDrm::new("libva-drm.so.2").map(|drm| (va, drm)))
    } {
        Ok(api) => api,
        Err(error) => {
            tracing::debug!(%error, "VA-API libraries unavailable");
            return Vec::new();
        }
    };
    let api = Arc::new(Api { va, drm });
    let mut found = Vec::new();
    for path in paths {
        let Some(display) = Display::open(Arc::clone(&api), &path).map(Arc::new) else {
            continue;
        };
        let (Some(nv12), Some(profiles)) = (display.nv12(), display.profiles()) else {
            continue;
        };
        for profile in H264
            .into_iter()
            .chain(HEVC)
            .chain(AV1)
            .filter(|profile| profiles.contains(profile))
        {
            let Some(limits) = display.limits(profile) else {
                continue;
            };
            // Validate both orientations on this node, including context,
            // surfaces and NV12 readback. Do not combine different nodes.
            let smaller = (limits.0.min(DEFAULT_LIMIT.0), limits.1.min(DEFAULT_LIMIT.1));
            let sd = (limits.0.min(640), limits.1.min(480));
            let mut sizes = vec![limits, smaller, sd];
            sizes.dedup();
            for size in sizes {
                if size.0 == 0 || size.1 == 0 {
                    continue;
                }
                let capability = Capability {
                    display: Arc::clone(&display),
                    profile,
                    nv12,
                    max_size: size,
                };
                let usable = |size| {
                    Pool::create(&capability, size, 1)
                        .and_then(|pool| {
                            pool.get_image(pool.surfaces[0])?;
                            pool.with_mapping(|_| Ok(()))
                        })
                        .is_ok()
                };
                if usable(size) && (size.0 == size.1 || usable((size.1, size.0))) {
                    let (width, height) = size;
                    tracing::debug!(node = %path.display(), profile, width, height, "VA-API VLD capability");
                    found.push(capability);
                    break;
                }
            }
        }
    }
    found
}

pub(crate) fn max_size(codec: VideoCodec) -> Option<(u32, u32)> {
    let profiles: &[VAProfile::Type] = match codec {
        VideoCodec::H264 => &H264,
        VideoCodec::H265 => &HEVC,
        VideoCodec::Av1 => &AV1,
    };
    CAPABILITIES
        .iter()
        .filter(|cap| profiles.contains(&cap.profile))
        .map(|cap| cap.max_size)
        .max_by_key(|&(width, height)| width * height)
}

/// Keep the picture, scaling matrices and slices in the same codec ABI.
pub(super) enum Parameters<'a> {
    H264(
        &'a VAPictureParameterBufferH264,
        &'a VAIQMatrixBufferH264,
        &'a [VASliceParameterBufferH264],
        &'a [u8],
    ),
    Hevc(
        &'a abi::VAPictureParameterBufferHEVC,
        Option<&'a abi::VAIQMatrixBufferHEVC>,
        &'a [(abi::VASliceParameterBufferHEVC, &'a [u8])],
    ),
    Av1(
        &'a abi::VADecPictureParameterBufferAV1,
        &'a [abi::VASliceParameterBufferAV1],
        &'a [u8],
    ),
}

/// One synchronous decoding context and its reference/reconstruction surfaces.
pub(super) struct Pool {
    display: Arc<Display>,
    profile: VAProfile::Type,
    size: (u32, u32),
    config: VAConfigID,
    context: VAContextID,
    pub(super) surfaces: Vec<VASurfaceID>,
    image: VAImage,
}

impl Pool {
    pub(super) fn open(
        profiles: &[VAProfile::Type],
        size: (u32, u32),
        count: usize,
    ) -> Result<Self, DecodeError> {
        let mut error = DecodeError::Unsupported;
        for profile in profiles {
            for capability in CAPABILITIES
                .iter()
                .filter(|cap| cap.profile == *profile && fits_within(size, cap.max_size))
            {
                match Self::create(capability, size, count) {
                    Ok(pool) => return Ok(pool),
                    Err(cause) => error = cause,
                }
            }
        }
        Err(error)
    }

    pub(super) fn supports(
        &self,
        profiles: &[VAProfile::Type],
        size: (u32, u32),
        count: usize,
    ) -> bool {
        self.size == size && profiles.contains(&self.profile) && self.surfaces.len() >= count
    }

    fn create(
        capability: &Capability,
        size: (u32, u32),
        count: usize,
    ) -> Result<Self, DecodeError> {
        let display = &capability.display;
        let (width, height) = size;
        let va = &display.api.va;
        let raw = display.raw;
        let mut pool = Self {
            display: Arc::clone(display),
            profile: capability.profile,
            size,
            config: VA_INVALID_ID,
            context: VA_INVALID_ID,
            surfaces: Vec::new(),
            image: VAImage {
                image_id: VA_INVALID_ID,
                ..VAImage::default()
            },
        };
        let mut attrib = VAConfigAttrib {
            type_: VAConfigAttribType::VAConfigAttribRTFormat,
            value: VA_RT_FORMAT_YUV420,
        };
        let mut surfaces = vec![VA_INVALID_ID; count];
        let mut image_format = capability.nv12;
        // SAFETY: same initialized display for all calls; VA inputs and outputs
        // are valid through the calls, and each successful allocation belongs
        // to pool. Sizes come from checked caps and coded dimensions.
        unsafe {
            display.check(
                va.vaCreateConfig(
                    raw,
                    pool.profile,
                    VAEntrypoint::VAEntrypointVLD,
                    &mut attrib,
                    1,
                    &mut pool.config,
                ),
                "create_decode_config",
            )?;
            display.check(
                va.vaCreateSurfaces(
                    raw,
                    VA_RT_FORMAT_YUV420,
                    width,
                    height,
                    surfaces.as_mut_ptr(),
                    count as u32,
                    null_mut(),
                    0,
                ),
                "create_surfaces",
            )?;
            pool.surfaces = surfaces;
            display.check(
                va.vaCreateContext(
                    raw,
                    pool.config,
                    width as i32,
                    height as i32,
                    VA_PROGRESSIVE as i32,
                    pool.surfaces.as_mut_ptr(),
                    count as i32,
                    &mut pool.context,
                ),
                "create_decode_context",
            )?;
            display.check(
                va.vaCreateImage(
                    raw,
                    &mut image_format,
                    width as i32,
                    height as i32,
                    &mut pool.image,
                ),
                "create_nv12_image",
            )?;
        }
        if pool.image.format.fourcc != VA_FOURCC_NV12 || pool.image.num_planes != 2 {
            return Err(DecodeError::HardwareFailure);
        }
        Ok(pool)
    }

    pub(super) fn submit(
        &mut self,
        surface: VASurfaceID,
        params: Parameters<'_>,
        cancel: &AtomicBool,
    ) -> Result<(), DecodeError> {
        use VABufferType::*;
        check_cancel(cancel)?;
        let display = &self.display;
        let va = &display.api.va;
        let raw = display.raw;
        let mut buffers = Buffers {
            pool: self,
            ids: Vec::with_capacity(4),
        };
        match params {
            Parameters::H264(picture, matrix, slices, bytes) => {
                buffers.push(VAPictureParameterBufferType, std::slice::from_ref(picture))?;
                buffers.push(VAIQMatrixBufferType, std::slice::from_ref(matrix))?;
                buffers.slices(slices, bytes)?;
            }
            Parameters::Hevc(picture, matrix, slices) => {
                buffers.push(VAPictureParameterBufferType, std::slice::from_ref(picture))?;
                if let Some(matrix) = matrix {
                    buffers.push(VAIQMatrixBufferType, std::slice::from_ref(matrix))?;
                }
                // Mesa supplies a NAL prefix per HEVC data buffer. Concatenating raw
                // slices into one buffer loses every slice boundary after the first.
                for (control, nal) in slices {
                    buffers.slices(std::slice::from_ref(control), nal)?;
                }
            }
            Parameters::Av1(picture, tiles, bytes) => {
                buffers.push(VAPictureParameterBufferType, std::slice::from_ref(picture))?;
                buffers.slices(tiles, bytes)?;
            }
        }
        check_cancel(cancel)?;
        // SAFETY: context, surface and buffers belong to this pool. Once a
        // picture begins, pair it with vaEndPicture even if rendering fails.
        unsafe {
            display.check(
                va.vaBeginPicture(raw, self.context, surface),
                "begin_picture",
            )?;
            let rendered = display.check(
                va.vaRenderPicture(
                    raw,
                    self.context,
                    buffers.ids.as_mut_ptr(),
                    buffers.ids.len() as i32,
                ),
                "render_picture",
            );
            let ended = display.check(va.vaEndPicture(raw, self.context), "end_picture");
            rendered.and(ended)?;
            display.check(va.vaSyncSurface(raw, surface), "sync_surface")?;
        }
        check_cancel(cancel)
    }

    pub(super) fn read(
        &self,
        surface: VASurfaceID,
        visible: VisibleRect,
        cancel: &AtomicBool,
    ) -> Result<Frame, DecodeError> {
        check_cancel(cancel)?;
        self.get_image(surface)?;
        check_cancel(cancel)?;
        let packed = self.with_mapping(|ptr| {
            let size = self.image.data_size as usize;
            if size > isize::MAX as usize {
                return Err(DecodeError::HardwareFailure);
            }
            pack_planes(size, &self.image, visible, |start, width| {
                // SAFETY: the mapping is live and pack_planes validates the
                // offsets. vaGetImage initialized the pixels in this row;
                // pitch padding is deliberately not read.
                unsafe { std::slice::from_raw_parts(ptr.add(start), width) }
            })
        })?;
        check_cancel(cancel)?;
        Ok(Frame {
            width: visible.width,
            height: visible.height,
            data: packed,
        })
    }

    fn get_image(&self, surface: VASurfaceID) -> Result<(), DecodeError> {
        // vaDeriveImage is optional; a separate NV12 image is portable.
        let (width, height) = self.size;
        let display = &self.display;
        // SAFETY: this surface and image belong to the pool's display.
        let status = unsafe {
            display.api.va.vaGetImage(
                display.raw,
                surface,
                0,
                0,
                width,
                height,
                self.image.image_id,
            )
        };
        display.check(status, "get_nv12_image")
    }

    fn with_mapping<T>(
        &self,
        read: impl FnOnce(*const u8) -> Result<T, DecodeError>,
    ) -> Result<T, DecodeError> {
        let va = &self.display.api.va;
        let raw = self.display.raw;
        let buf = self.image.buf;
        let mut ptr = null_mut();
        // SAFETY: the buffer belongs to this live image; ptr is writable.
        self.display.check(
            unsafe { va.vaMapBuffer(raw, buf, &mut ptr) },
            "map_nv12_image",
        )?;
        struct Mapping<'a> {
            pool: &'a Pool,
        }
        impl Drop for Mapping<'_> {
            fn drop(&mut self) {
                // SAFETY: this guard exists only for a successfully mapped buffer.
                let pool = self.pool;
                unsafe {
                    pool.display
                        .api
                        .va
                        .vaUnmapBuffer(pool.display.raw, pool.image.buf)
                };
            }
        }
        let _mapping = Mapping { pool: self };
        if ptr.is_null() {
            return Err(DecodeError::HardwareFailure);
        }
        read(ptr.cast())
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let va = &self.display.api.va;
        let raw = self.display.raw;
        // SAFETY: this pool owns all IDs and keeps their initialized display
        // alive. Tear down the context before its surfaces and config.
        unsafe {
            if self.image.image_id != VA_INVALID_ID {
                va.vaDestroyImage(raw, self.image.image_id);
            }
            if self.context != VA_INVALID_ID {
                va.vaDestroyContext(raw, self.context);
            }
            if !self.surfaces.is_empty() {
                va.vaDestroySurfaces(raw, self.surfaces.as_mut_ptr(), self.surfaces.len() as i32);
            }
            if self.config != VA_INVALID_ID {
                va.vaDestroyConfig(raw, self.config);
            }
        }
    }
}

struct Buffers<'a> {
    pool: &'a Pool,
    ids: Vec<VABufferID>,
}

impl Buffers<'_> {
    fn slices<T>(&mut self, params: &[T], bytes: &[u8]) -> Result<(), DecodeError> {
        self.push(VABufferType::VASliceParameterBufferType, params)?;
        // The compressed payload is one VA buffer element regardless of its byte count.
        self.create(
            VABufferType::VASliceDataBufferType,
            bytes
                .len()
                .try_into()
                .map_err(|_| DecodeError::InvalidInput)?,
            1,
            bytes.as_ptr().cast_mut().cast(),
        )
    }

    fn push<T>(&mut self, kind: VABufferType::Type, data: &[T]) -> Result<(), DecodeError> {
        let size = std::mem::size_of::<T>() as u32;
        let count = u32::try_from(data.len()).map_err(|_| DecodeError::InvalidInput)?;
        size.checked_mul(count).ok_or(DecodeError::InvalidInput)?;
        self.create(kind, size, count, data.as_ptr().cast_mut().cast())
    }

    fn create(
        &mut self,
        kind: VABufferType::Type,
        size: u32,
        count: u32,
        data: *mut std::ffi::c_void,
    ) -> Result<(), DecodeError> {
        let mut id = VA_INVALID_ID;
        let display = &self.pool.display;
        // SAFETY: callers supply the VA struct for kind, or bytes for slice
        // data. libva copies the provided element data during the call.
        let status = unsafe {
            display.api.va.vaCreateBuffer(
                display.raw,
                self.pool.context,
                kind,
                size,
                count,
                data,
                &mut id,
            )
        };
        display.check(status, "create_decode_buffer")?;
        self.ids.push(id);
        Ok(())
    }
}

impl Drop for Buffers<'_> {
    fn drop(&mut self) {
        let display = &self.pool.display;
        for id in &self.ids {
            // SAFETY: these IDs belong to this live pool's context.
            unsafe { display.api.va.vaDestroyBuffer(display.raw, *id) };
        }
    }
}
