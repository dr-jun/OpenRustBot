//! Store-only PKZIP writer (`server/share-zip.ts`): PKWARE APPNOTE 6.3 layout with no compression.

/// IEEE 802.3 CRC-32 (`node:zlib`'s `crc32`).
pub(super) fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Packs `files` under `{folder}/{path}` with stored entries (method 0, UTF-8 flag `0x0800`).
pub(super) fn zip_folder(folder: &str, files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut locals = Vec::new();
    let mut centrals = Vec::new();
    let mut offset: u32 = 0;

    for (path, data) in files {
        let full_name = format!("{folder}/{path}");
        let name = full_name.as_bytes();
        let checksum = crc32(data);
        let data_len = data.len() as u32;
        let name_len = name.len() as u16;

        let mut local = [0u8; 30];
        local[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        local[4..6].copy_from_slice(&20u16.to_le_bytes());
        local[6..8].copy_from_slice(&0x0800u16.to_le_bytes());
        local[14..18].copy_from_slice(&checksum.to_le_bytes());
        local[18..22].copy_from_slice(&data_len.to_le_bytes());
        local[22..26].copy_from_slice(&data_len.to_le_bytes());
        local[26..28].copy_from_slice(&name_len.to_le_bytes());

        let mut central = [0u8; 46];
        central[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        central[4..6].copy_from_slice(&20u16.to_le_bytes());
        central[6..8].copy_from_slice(&20u16.to_le_bytes());
        central[8..10].copy_from_slice(&0x0800u16.to_le_bytes());
        central[16..20].copy_from_slice(&checksum.to_le_bytes());
        central[20..24].copy_from_slice(&data_len.to_le_bytes());
        central[24..28].copy_from_slice(&data_len.to_le_bytes());
        central[28..30].copy_from_slice(&name_len.to_le_bytes());
        central[42..46].copy_from_slice(&offset.to_le_bytes());

        locals.extend_from_slice(&local);
        locals.extend_from_slice(name);
        locals.extend_from_slice(data);
        centrals.extend_from_slice(&central);
        centrals.extend_from_slice(name);
        offset = offset
            .saturating_add(30)
            .saturating_add(name.len() as u32)
            .saturating_add(data_len);
    }

    let count = files.len() as u16;
    let dir_len = centrals.len() as u32;
    let mut end = [0u8; 22];
    end[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    end[8..10].copy_from_slice(&count.to_le_bytes());
    end[10..12].copy_from_slice(&count.to_le_bytes());
    end[12..16].copy_from_slice(&dir_len.to_le_bytes());
    end[16..20].copy_from_slice(&offset.to_le_bytes());

    let mut out = Vec::with_capacity(locals.len() + centrals.len() + end.len());
    out.extend_from_slice(&locals);
    out.extend_from_slice(&centrals);
    out.extend_from_slice(&end);
    out
}
