//! Prepares the flash contents in which the firmware of a new machine keeps its settings.
//!
//! They start with the keys for Secure Boot, so that the machine only starts software that
//! Microsoft signed: Windows itself, and the loaders of the common Linux distributions.

use std::io;

/// UEFI's identifiers. Their first three parts are little-endian in memory.
type Guid = [u8; 16];
const GLOBAL_VARIABLE: Guid = guid(0x8be4df61, 0x93ca, 0x11d2, 0xaa0d_00e098032b8c);
const IMAGE_SECURITY: Guid = guid(0xd719b2cb, 0x3d3a, 0x4596, 0xa3bc_dad00e67656f);
const X509: Guid = guid(0xa5c059a1, 0x94e4, 0x4aa7, 0x87b5_ab155c2bf072);
const SHA256: Guid = guid(0xc1c41626, 0x504c, 0x4092, 0xaca9_41f936934328);
const AUTHENTICATED_STORE: Guid = guid(0xaaf32c78, 0x947b, 0x439a, 0xa180_2e144ec37792);
/// Who added a key. Only informative.
const MICROSOFT: Guid = guid(0x77fa9abd, 0x0359, 0x4d32, 0xbd60_28f4e78f784b);
const OURSELVES: Guid = guid(0x7d3b7a52, 0x5a0e, 0x4b1c, 0x9f27_c1d5a3e8604b);

const PLATFORM_KEY: &[u8] = include_bytes!("../../../firmware/keys/platform.der");
/// May change the lists below.
const EXCHANGE_KEYS: &[&[u8]] = &[
    include_bytes!("../../../firmware/keys/kek-microsoft-2011.der"),
    include_bytes!("../../../firmware/keys/kek-microsoft-2023.der"),
];
/// May sign what the machine starts.
const ALLOWED: &[&[u8]] = &[
    include_bytes!("../../../firmware/keys/db-windows-2011.der"),
    include_bytes!("../../../firmware/keys/db-windows-uefi-2023.der"),
    include_bytes!("../../../firmware/keys/db-microsoft-uefi-2011.der"),
    include_bytes!("../../../firmware/keys/db-microsoft-uefi-2023.der"),
    include_bytes!("../../../firmware/keys/db-microsoft-option-rom-2023.der"),
];
/// The hash of nothing. Windows expects the list of forbidden software to exist, and adds to it.
const FORBIDDEN: [u8; 32] = [
    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
    0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
];

const fn guid(a: u32, b: u16, c: u16, d: u64) -> Guid {
    let (a, b, c, d) = (
        a.to_le_bytes(),
        b.to_le_bytes(),
        c.to_le_bytes(),
        d.to_be_bytes(),
    );
    [
        a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d[0], d[1], d[2], d[3], d[4], d[5], d[6],
        d[7],
    ]
}

/// Adds the keys to `empty`, the settings that come with the firmware.
pub fn with_secure_boot(empty: &[u8]) -> io::Result<Vec<u8>> {
    let invalid = |what| io::Error::new(io::ErrorKind::InvalidData, what);
    let mut flash = empty.to_vec();
    // The flash volume's header says how long it is. The store follows.
    let header = flash.get(48..50).ok_or_else(|| invalid("too short"))?;
    let store = usize::from(u16::from_le_bytes([header[0], header[1]]));
    const STORE_HEADER: usize = 28;
    let is_store = flash.get(store..store + 16) == Some(&AUTHENTICATED_STORE);
    let start = store + STORE_HEADER;
    if !is_store || flash.get(start..start + 16) != Some(&[0xff; 16]) {
        return Err(invalid("the firmware's settings are not empty"));
    }

    let certificates = |owner, keys: &[&[u8]]| -> Vec<u8> {
        keys.iter()
            .flat_map(|key| signature_list(X509, owner, key))
            .collect()
    };
    let mut variables = Vec::new();
    let mut add = |name, vendor, data: Vec<u8>| {
        variables.extend(variable(name, vendor, &data));
        variables.resize(variables.len().next_multiple_of(4), 0xff);
    };
    add("db", IMAGE_SECURITY, certificates(MICROSOFT, ALLOWED));
    add(
        "dbx",
        IMAGE_SECURITY,
        signature_list(SHA256, MICROSOFT, &FORBIDDEN),
    );
    add(
        "KEK",
        GLOBAL_VARIABLE,
        certificates(MICROSOFT, EXCHANGE_KEYS),
    );
    // Its presence is what turns Secure Boot on.
    add(
        "PK",
        GLOBAL_VARIABLE,
        certificates(OURSELVES, &[PLATFORM_KEY]),
    );

    let place = flash.get_mut(start..start + variables.len());
    let place = place.ok_or_else(|| invalid("the keys do not fit"))?;
    place.copy_from_slice(&variables);
    Ok(flash)
}

fn signature_list(kind: Guid, owner: Guid, signature: &[u8]) -> Vec<u8> {
    let size = 16 + signature.len() as u32;
    let mut list = kind.to_vec();
    for value in [28 + size, 0, size] {
        list.extend(value.to_le_bytes());
    }
    list.extend(owner);
    list.extend(signature);
    list
}

fn variable(name: &str, vendor: Guid, data: &[u8]) -> Vec<u8> {
    const START: u16 = 0x55aa;
    const COMPLETE: u8 = 0x3f;
    /// Kept when off, visible to firmware and system, and only changed with a signature.
    const ATTRIBUTES: u32 = 0x27;
    let name: Vec<u8> = name
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut variable = START.to_le_bytes().to_vec();
    variable.extend([COMPLETE, 0]);
    variable.extend(ATTRIBUTES.to_le_bytes());
    variable.extend([0; 8]);
    // Changes must be newer than this: 1 January 2020.
    variable.extend(2020u16.to_le_bytes());
    variable.extend([1, 1]);
    variable.extend([0; 12]);
    variable.extend([0; 4]);
    variable.extend((name.len() as u32).to_le_bytes());
    variable.extend((data.len() as u32).to_le_bytes());
    variable.extend(vendor);
    variable.extend(name);
    variable.extend(data);
    variable
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> Vec<u8> {
        let mut flash = vec![0xff; 0x40000];
        flash[48..50].copy_from_slice(&72u16.to_le_bytes());
        flash[72..88].copy_from_slice(&AUTHENTICATED_STORE);
        flash
    }

    #[test]
    fn the_keys_can_be_read_back() {
        let flash = with_secure_boot(&empty()).unwrap();
        let word = |at: usize| u32::from_le_bytes(flash[at..at + 4].try_into().unwrap()) as usize;
        let (mut at, mut names) = (100, vec![]);
        while flash[at..at + 2] == [0xaa, 0x55] {
            let (name, data) = (word(at + 36), word(at + 40));
            let units = flash[at + 60..at + 60 + name - 2].as_chunks().0.iter();
            let units: Vec<u16> = units.map(|&unit| u16::from_le_bytes(unit)).collect();
            names.push(String::from_utf16(&units).unwrap());
            // The lists have to fill the variable exactly.
            let (start, mut list) = (at + 60 + name, 0);
            while list < data {
                list += word(start + list + 16);
            }
            assert_eq!(list, data);
            at = (start + data).next_multiple_of(4);
        }
        assert_eq!(names, ["db", "dbx", "KEK", "PK"]);
        assert!(with_secure_boot(&flash).is_err(), "only for a new machine");
        assert!(with_secure_boot(&[]).is_err());
    }

    #[test]
    fn identifiers_are_stored_the_way_uefi_does() {
        assert_eq!(
            GLOBAL_VARIABLE[..8],
            [0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93, 0xd2, 0x11]
        );
        assert_eq!(
            GLOBAL_VARIABLE[8..],
            [0xaa, 0x0d, 0, 0xe0, 0x98, 0x03, 0x2b, 0x8c]
        );
    }
}
