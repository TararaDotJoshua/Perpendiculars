//! What clients can ask about files, folders and the file system (MS-FSCC). Everything has its
//! own layout for each question.

use crate::Access;
use crate::files::{Facts, attributes};
use crate::names::Location;
use crate::status::Status;
use crate::wire::{Put, Result, set};
use rustix::fs::StatFs;

/// The answer to a question, and how much of it a client must have room for.
pub struct Info {
    pub bytes: Vec<u8>,
    pub fixed: usize,
}

impl Info {
    fn new(bytes: Vec<u8>) -> Self {
        let fixed = bytes.len();
        Self { bytes, fixed }
    }
}

/// Reading and writing can begin anywhere, and memory can be anywhere.
const NO_ALIGNMENT: u32 = 0;

fn put_times(out: &mut Vec<u8>, facts: &Facts) {
    for time in [facts.created, facts.accessed, facts.written, facts.changed] {
        out.u64(time);
    }
}

fn put_basic(out: &mut Vec<u8>, facts: &Facts) {
    put_times(out, facts);
    out.u32(facts.attributes);
    out.u32(0);
}

fn put_standard(out: &mut Vec<u8>, facts: &Facts, is_doomed: bool) {
    out.u64(facts.allocated);
    out.u64(facts.size);
    out.u32(facts.links);
    out.u8(is_doomed.into());
    out.u8(facts.is_directory().into());
    out.u16(0);
}

/// A name with its length in front, which is all that can be cut off.
fn put_name(mut out: Vec<u8>, name: &str) -> Info {
    let at = out.len();
    out.u32(0);
    let fixed = out.len();
    out.utf16(name);
    let len = (out.len() - fixed) as u32;
    set(&mut out, at, &len.to_le_bytes());
    Info { bytes: out, fixed }
}

/// Times, sizes and attributes, as the answers to opening and closing have them.
pub fn put_summary(out: &mut Vec<u8>, facts: &Facts) {
    put_times(out, facts);
    out.u64(facts.allocated);
    out.u64(facts.size);
    out.u32(facts.attributes);
}

/// Answers a question about a file.
pub fn file(
    class: u8,
    facts: &Facts,
    location: &Location,
    access: u32,
    is_doomed: bool,
) -> Result<Info> {
    let mut out = Vec::new();
    match class {
        // Basic, Standard, Internal, Ea, Access
        4 => put_basic(&mut out, facts),
        5 => put_standard(&mut out, facts, is_doomed),
        6 => out.u64(facts.id),
        7 => out.u32(0),
        8 => out.u32(access),
        // Name
        9 => return Ok(put_name(out, &location.to_guest())),
        // Position, Mode, Alignment
        14 => out.u64(0),
        16 => out.u32(0),
        17 => out.u32(NO_ALIGNMENT),
        // All of the above
        18 => {
            put_basic(&mut out, facts);
            put_standard(&mut out, facts, is_doomed);
            out.u64(facts.id);
            out.u32(0);
            out.u32(access);
            out.u64(0);
            out.u32(0);
            out.u32(NO_ALIGNMENT);
            return Ok(put_name(out, &location.to_guest()));
        }
        // Stream: files have their content and nothing else.
        22 => {
            if !facts.is_directory() {
                const NAME: &str = "::$DATA";
                out.u32(0);
                out.u32(2 * NAME.len() as u32);
                out.u64(facts.size);
                out.u64(facts.allocated);
                out.utf16(NAME);
            }
        }
        // Compression
        28 => {
            out.u64(facts.size);
            out.zeros(8);
        }
        // NetworkOpen
        34 => {
            put_summary(&mut out, facts);
            out.u32(0);
        }
        // AttributeTag
        35 => {
            out.u32(facts.attributes);
            out.u32(0);
        }
        // NormalizedName
        // NormalizedName. Virus scanners want it for each file, which takes Windows three requests.
        // Without an answer, it finds out for itself, as with older servers.
        48 => return Err(Status::NOT_SUPPORTED),
        // Id
        59 => {
            out.u64(facts.volume as u64);
            out.u64(facts.id);
            out.u64(0);
        }
        _ => return Err(Status::INVALID_INFO_CLASS),
    }
    Ok(Info::new(out))
}

/// What the file system of the share can do.
const CASE_PRESERVED: u32 = 0x2;
const UNICODE: u32 = 0x4;
const READ_ONLY_VOLUME: u32 = 0x8_0000;

/// Answers a question about the file system.
pub fn volume(
    class: u8,
    stat: &StatFs,
    access: Access,
    label: &str,
    id: &[u8; 16],
) -> Result<Info> {
    // Windows counts in sectors, of which several make a unit.
    const SECTOR: u32 = 512;
    let unit = stat.f_bsize.max(SECTOR);
    let sectors = unit / SECTOR;
    let is_read_only = access == Access::ReadOnly;
    let mut out = Vec::new();
    match class {
        // Volume
        1 => {
            out.u64(0);
            out.bytes(&id[..4]);
            out.u32(2 * label.encode_utf16().count() as u32);
            out.u16(0);
            let fixed = out.len();
            out.utf16(label);
            return Ok(Info { bytes: out, fixed });
        }
        // Size
        3 => {
            out.u64(stat.f_blocks);
            out.u64(stat.f_bavail);
            out.u32(sectors);
            out.u32(SECTOR);
        }
        // Device: a disk, which is there
        4 => {
            out.u32(7);
            out.u32(0x20 | if is_read_only { 2 } else { 0 });
        }
        // Attribute
        5 => {
            let read_only = if is_read_only { READ_ONLY_VOLUME } else { 0 };
            out.u32(CASE_PRESERVED | UNICODE | read_only);
            out.u32(255);
            // Some programs refuse to work with anything else.
            return Ok(put_name(out, "NTFS"));
        }
        // FullSize
        7 => {
            out.u64(stat.f_blocks);
            out.u64(stat.f_bavail);
            out.u64(stat.f_bfree);
            out.u32(sectors);
            out.u32(SECTOR);
        }
        // ObjectId
        8 => {
            out.bytes(id);
            out.zeros(48);
        }
        // SectorSize: aligned to the disk
        11 => {
            out.u32(SECTOR);
            (0..3).for_each(|_| out.u32(unit));
            out.u32(3);
            out.zeros(8);
        }
        _ => return Err(Status::INVALID_INFO_CLASS),
    }
    Ok(Info::new(out))
}

/// Says that everybody may do everything, or read everything. What is really possible is up to
/// the Mac.
pub fn security(parts: u32, access: u32) -> Vec<u8> {
    const OWNER: u32 = 1;
    const GROUP: u32 = 2;
    const RIGHTS: u32 = 4;
    const RIGHTS_PRESENT: u16 = 4;
    const SELF_RELATIVE: u16 = 0x8000;
    const EVERYBODY: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    const HEADER: usize = 20;

    let mut out = Vec::new();
    out.u16(1);
    let has_rights = parts & RIGHTS != 0;
    out.u16(SELF_RELATIVE | if has_rights { RIGHTS_PRESENT } else { 0 });
    out.zeros(16);
    for (part, field) in [(OWNER, 4), (GROUP, 8)] {
        if parts & part != 0 {
            let at = out.len() as u32;
            set(&mut out, field, &at.to_le_bytes());
            out.bytes(&EVERYBODY);
        }
    }
    if has_rights {
        let at = out.len() as u32;
        set(&mut out, HEADER - 4, &at.to_le_bytes());
        // A list with one entry, which allows something and is inherited.
        out.bytes(&[2, 0]);
        out.u16(8 + 8 + EVERYBODY.len() as u16);
        out.u32(1);
        out.bytes(&[0, 3]);
        out.u16(8 + EVERYBODY.len() as u16);
        out.u32(access);
        out.bytes(&EVERYBODY);
    }
    out
}

/// How folders can be listed: the numbers of the layouts in the protocol.
const LIST_DIRECTORY: u8 = 1;
const LIST_FULL: u8 = 2;
const LIST_BOTH: u8 = 3;
const LIST_NAMES: u8 = 12;
const LIST_ID_BOTH: u8 = 37;
const LIST_ID_FULL: u8 = 38;
const LIST_ID_EXTENDED: u8 = 60;

pub fn can_list(class: u8) -> bool {
    matches!(
        class,
        LIST_DIRECTORY
            | LIST_FULL
            | LIST_BOTH
            | LIST_NAMES
            | LIST_ID_BOTH
            | LIST_ID_FULL
            | LIST_ID_EXTENDED
    )
}

/// One line of a listing. The first field, where the next one is, stays empty.
pub fn put_child(class: u8, out: &mut Vec<u8>, name: &str, facts: &Facts) {
    out.zeros(8);
    if class != LIST_NAMES {
        put_times(out, facts);
        out.u64(facts.size);
        out.u64(facts.allocated);
        out.u32(facts.attributes);
    }
    out.u32(2 * name.encode_utf16().count() as u32);
    if !matches!(class, LIST_NAMES | LIST_DIRECTORY) {
        // Size of the extended attributes
        out.u32(0);
    }
    const SHORT_NAME: usize = 26;
    match class {
        LIST_BOTH => out.zeros(SHORT_NAME),
        LIST_ID_BOTH => {
            out.zeros(SHORT_NAME + 2);
            out.u64(facts.id);
        }
        LIST_ID_FULL => {
            out.u32(0);
            out.u64(facts.id);
        }
        LIST_ID_EXTENDED => {
            out.u32(0);
            out.u64(facts.id);
            out.u64(0);
        }
        _ => {}
    }
    out.utf16(name);
}

/// The attribute that clients can change. Zero means that they do not want to.
pub fn wants_read_only(attributes: u32) -> Option<bool> {
    (attributes != 0).then_some(attributes & attributes::READ_ONLY != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Fields;

    const FACTS: Facts = Facts {
        created: 1,
        accessed: 2,
        written: 3,
        changed: 4,
        size: 5,
        allocated: 6,
        attributes: attributes::NORMAL,
        id: 7,
        volume: 8,
        links: 1,
    };

    /// The fixed sizes in MS-FSCC.
    #[test]
    fn layouts_have_the_sizes_of_the_specification() {
        let place = Location::default();
        for (class, size) in [
            (4, 40),
            (5, 24),
            (6, 8),
            (7, 4),
            (8, 4),
            (9, 4),
            (14, 8),
            (16, 4),
            (17, 4),
            (18, 100),
            (22, 38),
            (28, 16),
            (34, 56),
            (35, 8),
            (59, 24),
        ] {
            let info = file(class, &FACTS, &place, 0, false).unwrap();
            assert_eq!(info.fixed, size, "class {class}");
        }
        for (class, size) in [
            (LIST_DIRECTORY, 64),
            (LIST_FULL, 68),
            (LIST_BOTH, 94),
            (LIST_NAMES, 12),
            (LIST_ID_BOTH, 104),
            (LIST_ID_FULL, 80),
            (LIST_ID_EXTENDED, 88),
        ] {
            let mut out = Vec::new();
            put_child(class, &mut out, "ab", &FACTS);
            assert_eq!(out.len(), size + 4, "class {class}");
        }
        assert!(file(1, &FACTS, &place, 0, false).is_err());
    }

    #[test]
    fn security_descriptors_point_to_their_parts() {
        let out = security(7, 0x1f_01ff);
        let fields = Fields(&out);
        assert_eq!(fields.u32(4), Ok(20));
        assert_eq!(fields.u32(8), Ok(32));
        assert_eq!(fields.u32(16), Ok(44));
        assert_eq!(fields.u16(46), Ok(28));
        assert_eq!(out.len(), 44 + 28);
        assert_eq!(security(0, 0).len(), 20);
    }
}
