use super::super::adapter_type;
use anyhow::Result;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIDevice, IDXGIFactory1,
};
use windows::core::Interface;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct EncodingAdapter {
    #[serde(default)]
    pub id: Option<crate::media::selection::GpuId>,
    pub luid: u64,
    pub vendor: u32,
    pub name: String,
    /// User-mode driver version; 0 when unknown.
    #[serde(default)]
    pub driver: u64,
}

/// Video adapter inventory. Display enumeration and source capture keep IDD outputs.
pub(crate) fn encoding_adapters() -> Result<Vec<EncodingAdapter>> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut result = Vec::new();
        for index in 0..64 {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(a) => a,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            let desc = adapter.GetDesc1()?;
            if matches!(desc.VendorId, 0x10de | 0x1002 | 0x8086) {
                if adapter_type::indirect(desc.AdapterLuid) == Some(true) {
                    continue;
                }
                result.push(EncodingAdapter {
                    id: adapter_type::address(desc.AdapterLuid).map(|location| {
                        crate::media::selection::GpuId {
                            vendor: desc.VendorId,
                            device: desc.DeviceId,
                            subsystem: desc.SubSysId,
                            revision: desc.Revision,
                            location,
                        }
                    }),
                    luid: (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
                        | u64::from(desc.AdapterLuid.LowPart),
                    vendor: desc.VendorId,
                    name: String::from_utf16_lossy(
                        &desc.Description[..desc
                            .Description
                            .iter()
                            .position(|c| *c == 0)
                            .unwrap_or(desc.Description.len())],
                    ),
                    driver: adapter
                        .CheckInterfaceSupport(&IDXGIDevice::IID)
                        .map_or(0, |version| version as u64),
                });
            }
        }
        Ok(result)
    }
}
