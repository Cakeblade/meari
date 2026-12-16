//! Embeds the Meari Windows application icon into the `meari-tray` executable without external tools.

use std::env;
use std::fs;
use std::path::PathBuf;

const ICON_PATH: &str = "assets/meari.ico";
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    println!("cargo:rerun-if-changed={ICON_PATH}");
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    let out_dir = env::var_os("OUT_DIR").map(PathBuf::from);
    let (Some(manifest_dir), Some(out_dir)) = (manifest_dir, out_dir) else {
        return;
    };

    let Ok(ico) = fs::read(manifest_dir.join(ICON_PATH)) else {
        return;
    };
    let Some(res) = build_icon_res(&ico) else {
        return;
    };

    let res_path = out_dir.join("meari-icon.res");
    if fs::write(&res_path, res).is_ok() {
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

fn build_icon_res(ico: &[u8]) -> Option<Vec<u8>> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([*ico.first()?, *ico.get(1)?]);
    let kind = u16::from_le_bytes([*ico.get(2)?, *ico.get(3)?]);
    let count = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]);
    if reserved != 0 || kind != 1 || count == 0 {
        return None;
    }

    let mut out = Vec::with_capacity(ico.len() + 512);
    // Leading 32-byte empty resource header identifying a 32-bit Windows .res file.
    append_res_entry(&mut out, 0, 0, 0, 0, &[]);

    let mut group = Vec::with_capacity(6 + usize::from(count) * 14);
    group.extend_from_slice(&0_u16.to_le_bytes());
    group.extend_from_slice(&1_u16.to_le_bytes());
    group.extend_from_slice(&count.to_le_bytes());

    for index in 0..count {
        let entry_offset = 6_usize.checked_add(usize::from(index).checked_mul(16)?)?;
        let entry = ico.get(entry_offset..entry_offset.checked_add(16)?)?;
        let size = usize::try_from(u32::from_le_bytes([
            *entry.get(8)?,
            *entry.get(9)?,
            *entry.get(10)?,
            *entry.get(11)?,
        ]))
        .ok()?;
        let data_offset = usize::try_from(u32::from_le_bytes([
            *entry.get(12)?,
            *entry.get(13)?,
            *entry.get(14)?,
            *entry.get(15)?,
        ]))
        .ok()?;
        let frame = ico.get(data_offset..data_offset.checked_add(size)?)?;
        let icon_id = index.checked_add(1)?;

        append_res_entry(&mut out, RT_ICON, icon_id, 0x1010, 0x0409, frame);
        group.extend_from_slice(entry.get(..12)?);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    append_res_entry(&mut out, RT_GROUP_ICON, 1, 0x1030, 0x0409, &group);
    Some(out)
}

fn append_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_name: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    let Ok(data_size) = u32::try_from(data.len()) else {
        return;
    };
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32_u32.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&res_name.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
