#!/bin/sh
# Run with bindgen-cli 0.70.1 and Intel libva headers from tag 2.24.1.
# This is a maintenance tool; Cargo never runs it.
set -eu
cd "$(dirname "$0")"
include_dir=${1:-/usr/include}

bindgen "$include_dir/va/va.h" \
    --output src/va.rs --with-derive-default --no-layout-tests \
    --constified-enum-module 'VA.*' \
    --allowlist-type 'VA(PictureH264|PictureParameterBufferH264|IQMatrixBufferH264|SliceParameterBufferH264)' \
    --allowlist-var 'VA_(INVALID_ID|FOURCC_NV12|RT_FORMAT_YUV420|ATTRIB_NOT_SUPPORTED|PROGRESSIVE|STATUS_SUCCESS|PICTURE_H264_(INVALID|SHORT_TERM_REFERENCE|LONG_TERM_REFERENCE)|SLICE_DATA_FLAG_ALL)' \
    --allowlist-function 'va(ErrorStr|Initialize|Terminate|QueryVendorString|MaxNumProfiles|QueryConfigProfiles|GetConfigAttributes|CreateConfig|DestroyConfig|CreateSurfaces|DestroySurfaces|CreateContext|DestroyContext|CreateBuffer|DestroyBuffer|BeginPicture|RenderPicture|EndPicture|SyncSurface|MaxNumImageFormats|QueryImageFormats|CreateImage|DestroyImage|GetImage|MapBuffer|UnmapBuffer)' \
    --dynamic-loading LibVa --dynamic-link-require-all -- -I"$include_dir"

bindgen "$include_dir/va/va_drm.h" \
    --output src/drm.rs --no-layout-tests --allowlist-function vaGetDisplayDRM \
    --blocklist-type VADisplay --raw-line 'use super::va::VADisplay;' \
    --dynamic-loading LibVaDrm --dynamic-link-require-all -- -I"$include_dir"
