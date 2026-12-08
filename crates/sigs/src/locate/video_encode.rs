//! Windows hardware video encoder vendor gate locator.

use crate::{
   Found,
   index::Index,
   one,
};

const PCI_VENDOR_AMD: u32 = 0x1002;
const PCI_VENDOR_NVIDIA: u32 = 0x10DE;
const PCI_VENDOR_INTEL: u32 = 0x8086;
const PCI_VENDOR_WARP: u32 = 0x1414;

/// Finds Discord's hardware encoder vendor gate (`backend_supports_vendor`).
///
/// The gate decides whether hardware encoder backends (`amd-dx11`, `wmf-gpu`,
/// `wmf-dx11`, `nvidia-*`, `intel-*`) may use an adapter of `vendor_id`.
pub fn hw_encode_vendor(ix: &Index<'_>) -> Found<usize> {
   let probe_fn = ix
      .literal(b"the backend doesn't encode on that adapter's vendor")
      .one("video encode vendor caller")?;
   let gate = one("video encode vendor gate", &probe_fn.calls())?;
   let func = ix.func(gate)?;
   let bytes = ix
      .image
      .read(func.start, func.size())
      .ok_or_else(|| format!("unreadable video encode vendor gate {gate:#x}"))?;
   for (name, vendor) in [
      ("WARP", PCI_VENDOR_WARP),
      ("NVIDIA", PCI_VENDOR_NVIDIA),
      ("Intel", PCI_VENDOR_INTEL),
      ("AMD", PCI_VENDOR_AMD),
   ] {
      let needle = vendor.to_le_bytes();
      if !bytes.windows(needle.len()).any(|window| window == needle) {
         return Err(format!(
            "video encode vendor gate {gate:#x} missing {name} vendor id {vendor:#x}"
         ));
      }
   }
   Ok(gate)
}
