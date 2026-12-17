pub use farwing_client_core::media::selection::*;

#[cfg(windows)]
pub(crate) fn resolve_gpu(id: Option<GpuId>) -> Option<u64> {
    let id = id?;
    let adapters = crate::platform::graphics::encoding_adapters().ok()?;
    resolve_gpu_from(
        id,
        adapters.iter().map(|adapter| (adapter.id, adapter.luid)),
    )
}
