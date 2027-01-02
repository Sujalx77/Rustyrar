//! How the files of a new 7Z archive are grouped, and with which settings they are compressed.

use std::io::Read;
use std::path::Path;

use crate::RustyRarError;
use crate::formats::{InputFile, InputItem, ItemKind};
use crate::model::{CompressionLevel, SevenZAdvanced};
use crate::progress::CancelToken;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;

/// Below this, the encoder of lzma-rust2 0.27 panics on data that does not compress.
const MIN_DICTIONARY: u32 = 64 << 10;
/// The largest size below the limit of the encoder that the format can name.
const MAX_DICTIONARY: u32 = 768 << 20;

/// The encoder uses about this many times the size of the dictionary.
const ENCODER_FACTOR: u64 = 11;

/// Files that are compressed together.
pub(crate) struct Block {
    pub items: Vec<InputItem>,
    /// The files are x86 programs, which get smaller with the BCJ filter.
    pub x86_filter: bool,
}

impl Block {
    pub fn size(&self) -> u64 {
        self.items.iter().map(|item| item.size).sum()
    }
}

/// The settings of `level` for files of `total_bytes` together, on this computer.
///
/// `Store` uses no dictionary, and every file is a block of its own.
pub fn sevenz_defaults(level: CompressionLevel, total_bytes: u64) -> SevenZAdvanced {
    let (dictionary, word_size, solid_block_size) = match level {
        CompressionLevel::Store => (0, 0, 0),
        CompressionLevel::Fast => (MIB, 32, 16 * MIB),
        CompressionLevel::Normal => (16 * MIB, 32, 256 * MIB),
        CompressionLevel::Maximum => (64 * MIB, 64, 512 * MIB),
        CompressionLevel::Ultra => (256 * MIB, 273, 1024 * MIB),
    };
    SevenZAdvanced {
        dictionary_size: limit_dictionary(dictionary as u32, total_bytes, physical_memory()),
        word_size,
        solid_block_size,
        encrypt_names: true,
    }
}

/// The settings to use: those of the caller, checked, or the ones of `level`.
pub(crate) fn settings(
    level: CompressionLevel,
    advanced: Option<&SevenZAdvanced>,
    total_bytes: u64,
) -> SevenZAdvanced {
    let Some(advanced) = advanced else {
        return sevenz_defaults(level, total_bytes);
    };
    let dictionary = advanced.dictionary_size;
    SevenZAdvanced {
        dictionary_size: limit_dictionary(dictionary, total_bytes, physical_memory()),
        ..advanced.clone()
    }
}

/// Reject settings that the encoder cannot use. `Store` has no dictionary and no words.
pub(crate) fn check_advanced(
    level: CompressionLevel,
    advanced: &SevenZAdvanced,
) -> Result<(), RustyRarError> {
    if level == CompressionLevel::Store {
        return Ok(());
    }
    let SevenZAdvanced {
        dictionary_size,
        word_size,
        ..
    } = *advanced;
    if !(MIN_DICTIONARY..=MAX_DICTIONARY).contains(&dictionary_size) {
        return Err(RustyRarError::InvalidInput(format!(
            "the dictionary size must be from {} KiB to {} MiB, not {dictionary_size} bytes",
            u64::from(MIN_DICTIONARY) / KIB,
            u64::from(MAX_DICTIONARY) / MIB,
        )));
    }
    if !(8..=273).contains(&word_size) {
        return Err(RustyRarError::InvalidInput(format!(
            "the word size must be from 8 to 273, not {word_size}"
        )));
    }
    Ok(())
}

/// A larger dictionary than the data is of no use, and the encoder has to stay below half of the
/// memory.
fn limit_dictionary(size: u32, total_bytes: u64, memory: u64) -> u32 {
    let data = total_bytes
        .checked_next_power_of_two()
        .unwrap_or(u64::MAX)
        .max(MIB);
    let limit = data.min(memory / (2 * ENCODER_FACTOR));
    // The result is not above `size`, so it fits.
    nameable(u64::from(size).min(limit)) as u32
}

/// The largest dictionary up to `size` that the format can name: 2^n or 3 * 2^n bytes. The encoder
/// library would name any other as a smaller one, and the archive could not be read.
fn nameable(size: u64) -> u64 {
    let Some(log) = size.checked_ilog2() else {
        return 0;
    };
    let power = 1 << log;
    if size - power >= power / 2 {
        power + power / 2
    } else {
        power
    }
}

/// Which files are next to each other in a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Order {
    /// By extension, then by name.
    Extension,
    /// By the path in the archive, about like 7-Zip.
    Path,
}

impl Order {
    /// The better order for `level` and files of `total_bytes` together, measured on source code,
    /// on mixed documents and images, and on 324 MB of Rust build files.
    ///
    /// Copies often have the same name and another extension (`x.rlib`, `x.rmeta`). By path they
    /// are neighbours. By extension they can be further apart than the dictionary reaches: the
    /// build files took 68 MB instead of 38 MB with `Normal`, and 67 MB instead of 37 MB with
    /// `Maximum`. So `Ultra` sorts by extension only if its dictionary reaches over all the data.
    /// Then the two orders were within 0.1% of each other: the documents and images were smaller
    /// by extension, the source code by path.
    pub fn of(level: CompressionLevel, total_bytes: u64, dictionary: u32) -> Self {
        if level == CompressionLevel::Ultra && total_bytes <= u64::from(dictionary) {
            Self::Extension
        } else {
            Self::Path
        }
    }
}

/// Group the files and links for solid compression, at most `solid_block_size` bytes in a block
/// unless a single file is larger. With 0 each file is on its own. They are sorted, so the order
/// in which the disk lists them does not matter.
///
/// With `find_programs`, x86 programs have blocks of their own. This reads the start of each file.
pub(crate) fn plan_blocks(
    mut items: Vec<InputItem>,
    solid_block_size: u64,
    order: Order,
    find_programs: bool,
    cancel: &CancelToken,
) -> Result<Vec<Block>, RustyRarError> {
    match order {
        Order::Extension => items.sort_by_cached_key(|item| {
            let path = Path::new(&item.archive_path);
            let part = |part: Option<&std::ffi::OsStr>| part.map(|p| p.to_owned());
            (
                part(path.extension()),
                part(path.file_name()),
                item.archive_path.clone(),
            )
        }),
        Order::Path => items.sort_by(|a, b| a.archive_path.cmp(&b.archive_path)),
    }
    let (mut programs, mut rest) = (Vec::new(), Vec::new());
    for item in items {
        cancel.check()?;
        let list = if find_programs && is_x86_program(&item) {
            &mut programs
        } else {
            &mut rest
        };
        list.push(item);
    }
    let mut blocks: Vec<Block> = Vec::new();
    // In a sorted list the programs come after the rest.
    for (items, x86_filter) in [(rest, false), (programs, true)] {
        let mut size = 0u64;
        for (i, item) in items.into_iter().enumerate() {
            size = size.saturating_add(item.size);
            match blocks.last_mut() {
                Some(block) if i > 0 && solid_block_size > 0 && size <= solid_block_size => {
                    block.items.push(item);
                }
                _ => {
                    size = item.size;
                    blocks.push(Block {
                        items: vec![item],
                        x86_filter,
                    });
                }
            }
        }
    }
    Ok(blocks)
}

/// Whether the file is a PE, ELF or Mach-O program for x86. An unreadable file is none, the error
/// comes when it is packed.
fn is_x86_program(item: &InputItem) -> bool {
    // No program is smaller.
    if item.kind != ItemKind::File || item.size < 4 * KIB {
        return false;
    }
    let mut head = Vec::new();
    let read = InputFile::open(&item.disk_path)
        .is_ok_and(|file| file.take(4 * KIB).read_to_end(&mut head).is_ok());
    read && has_x86_header(&head)
}

fn has_x86_header(head: &[u8]) -> bool {
    let bytes = |at: usize, len: usize| head.get(at..at.checked_add(len)?);
    let u32_at = |at| bytes(at, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let u16_at = |at| bytes(at, 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    match head {
        [b'M', b'Z', ..] => u32_at(0x3c).is_some_and(|at| {
            let at = at as usize;
            bytes(at, 4) == Some(b"PE\0\0") && matches!(u16_at(at + 4), Some(0x014c | 0x8664))
        }),
        // Little-endian, for the 386 or x86-64.
        [0x7f, b'E', b'L', b'F', _, 1, ..] => matches!(u16_at(18), Some(3 | 62)),
        [0xce | 0xcf, 0xfa, 0xed, 0xfe, ..] => matches!(u32_at(4), Some(7 | 0x0100_0007)),
        _ => false,
    }
}

/// How many of the next blocks, with these sizes, to compress at the same time. Together they stay
/// below half of the memory: each needs an encoder, and room for its result, which is at most about
/// as large as the block but is kept in a buffer that doubles when it is full.
pub(crate) fn blocks_at_once(
    sizes: impl Iterator<Item = u64>,
    threads: usize,
    dictionary: u32,
    memory: u64,
) -> usize {
    let encoder = ENCODER_FACTOR * u64::from(dictionary);
    let mut used = 0u64;
    sizes
        .take(threads)
        .take_while(|size| {
            used = used
                .saturating_add(encoder)
                .saturating_add(size.saturating_mul(2));
            used <= memory / 2
        })
        .count()
        .max(1)
}

/// The memory of this computer in bytes.
#[cfg(unix)]
pub(crate) fn physical_memory() -> u64 {
    // SAFETY: `sysconf` only reads its argument.
    let (pages, page) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    match (u64::try_from(pages), u64::try_from(page)) {
        (Ok(pages), Ok(page)) if pages > 0 && page > 0 => pages.saturating_mul(page),
        _ => UNKNOWN_MEMORY,
    }
}

#[cfg(windows)]
pub(crate) fn physical_memory() -> u64 {
    /// `MEMORYSTATUSEX`
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatus {
        length: u32,
        load: u32,
        total: u64,
        others: [u64; 6],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
    }
    let length = size_of::<MemoryStatus>() as u32;
    let mut status = MemoryStatus {
        length,
        ..Default::default()
    };
    // SAFETY: `status` has the layout and the length that the function expects.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 || status.total == 0 {
        return UNKNOWN_MEMORY;
    }
    status.total
}

/// Assumed if the system does not tell.
const UNKNOWN_MEMORY: u64 = 4 << 30;

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    fn item(name: &str, size: u64) -> InputItem {
        InputItem {
            disk_path: "/nonexistent".into(),
            archive_path: name.to_owned(),
            kind: ItemKind::File,
            mode: None,
            modified: None,
            size,
        }
    }

    fn names(blocks: &[Block]) -> Vec<Vec<&str>> {
        fn of(block: &Block) -> Vec<&str> {
            block
                .items
                .iter()
                .map(|item| item.archive_path.as_str())
                .collect()
        }
        blocks.iter().map(of).collect()
    }

    #[test]
    fn the_dictionary_leaves_half_of_the_memory() {
        let ultra = 256 * MIB as u32;
        assert_eq!(limit_dictionary(ultra, u64::MAX, 8 * GIB), ultra);
        // 1/22 of 4 GiB is 186 MiB, and the format can name 128 and 192.
        assert_eq!(limit_dictionary(ultra, u64::MAX, 4 * GIB), 128 * MIB as u32);
        assert_eq!(
            limit_dictionary(ultra, 10_000_000, 8 * GIB),
            16 * MIB as u32
        );
        assert_eq!(limit_dictionary(ultra, 0, 8 * GIB), MIB as u32);
    }

    #[test]
    fn dictionaries_have_sizes_the_format_can_name() {
        for (size, expected) in [
            (0, 0),
            (4096, 4096),
            (6143, 4096),
            (6144, 6144),
            (8191, 6144),
        ] {
            assert_eq!(nameable(size), expected, "{size}");
        }
        assert_eq!(nameable(100 * MIB), 96 * MIB);
    }

    #[test]
    fn blocks_are_filled_up_to_the_limit() {
        let items = || {
            [
                ("b.txt", 6),
                ("z/a.txt", 5),
                ("c.rs", 4),
                ("big.rs", 100),
                ("none", 1),
            ]
            .map(|(name, size)| item(name, size))
            .to_vec()
        };
        let plan = |items, solid, order| {
            plan_blocks(items, solid, order, true, &CancelToken::new()).unwrap()
        };
        let by_extension = [
            vec!["none"],
            vec!["big.rs"],
            vec!["c.rs", "z/a.txt"],
            vec!["b.txt"],
        ];
        assert_eq!(names(&plan(items(), 10, Order::Extension)), by_extension);
        let by_path = [
            vec!["b.txt"],
            vec!["big.rs"],
            vec!["c.rs", "none", "z/a.txt"],
        ];
        assert_eq!(names(&plan(items(), 10, Order::Path)), by_path);
        let sorted = [
            (Order::Extension, by_extension.concat()),
            (Order::Path, by_path.concat()),
        ];
        for (order, sorted) in sorted {
            let alone: Vec<_> = sorted.into_iter().map(|name| vec![name]).collect();
            assert_eq!(names(&plan(items(), 0, order)), alone);
            // The order on the disk makes no difference.
            for solid in [0, 10] {
                let mut reversed = items();
                reversed.reverse();
                let blocks = plan(items(), solid, order);
                assert_eq!(names(&plan(reversed, solid, order)), names(&blocks));
            }
            assert!(plan(Vec::new(), 10, order).is_empty());
        }
    }

    #[test]
    fn ultra_sorts_by_extension_if_the_dictionary_reaches_over_all_the_data() {
        let dictionary = 64 * MIB as u32;
        let order = |level, total| Order::of(level, total, dictionary);
        assert_eq!(order(CompressionLevel::Ultra, 64 * MIB), Order::Extension);
        assert_eq!(order(CompressionLevel::Ultra, 64 * MIB + 1), Order::Path);
        assert_eq!(order(CompressionLevel::Maximum, 1), Order::Path);
    }

    #[test]
    fn looking_for_programs_can_be_cancelled_or_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("program");
        let mut data = vec![0; 4096];
        data[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 7, 0, 0, 1]);
        std::fs::write(&path, data).unwrap();
        let items = || {
            vec![InputItem {
                disk_path: path.clone(),
                ..item("program", 4096)
            }]
        };
        let cancel = CancelToken::new();
        for find in [true, false] {
            let blocks = plan_blocks(items(), 10, Order::Path, find, &cancel).unwrap();
            assert_eq!(blocks[0].x86_filter, find);
        }
        cancel.cancel();
        let result = plan_blocks(items(), 10, Order::Path, true, &cancel);
        assert!(matches!(result, Err(RustyRarError::Cancelled)));
    }

    #[test]
    fn several_blocks_share_half_of_the_memory() {
        let at_once = |sizes: &[u64], threads, dictionary: u64, memory| {
            blocks_at_once(sizes.iter().copied(), threads, dictionary as u32, memory)
        };
        let normal = [256 * MIB; 20];
        assert_eq!(at_once(&normal, 8, 16 * MIB, 32 * GIB), 8);
        // 688 MiB for each block.
        assert_eq!(at_once(&normal, 8, 16 * MIB, 4 * GIB), 2);
        assert_eq!(at_once(&normal, 1, 16 * MIB, 32 * GIB), 1);
        // A block that does not fit is compressed alone.
        assert_eq!(at_once(&[100 * GIB, 1], 8, 16 * MIB, 8 * GIB), 1);
        assert_eq!(at_once(&[1, 100 * GIB], 8, 16 * MIB, 8 * GIB), 1);
    }

    #[test]
    fn x86_programs_are_recognised() {
        let with = |start: &[u8], at: usize, value: &[u8]| {
            let mut head = vec![0; 4096];
            head[..start.len()].copy_from_slice(start);
            head[at..at + value.len()].copy_from_slice(value);
            head
        };
        let elf = b"\x7fELF\x02\x01";
        assert!(has_x86_header(&with(elf, 18, &[62, 0])));
        assert!(!has_x86_header(&with(elf, 18, &[183, 0])));
        let mach_o = [0xcf, 0xfa, 0xed, 0xfe];
        assert!(has_x86_header(&with(&mach_o, 4, &[7, 0, 0, 1])));
        assert!(!has_x86_header(&with(&mach_o, 4, &[12, 0, 0, 1])));
        let pe = |machine: [u8; 2]| {
            let mut head = with(b"MZ", 0x80, b"PE\0\0");
            head[0x3c] = 0x80;
            head[0x84..0x86].copy_from_slice(&machine);
            head
        };
        assert!(has_x86_header(&pe([0x64, 0x86])));
        assert!(!has_x86_header(&pe([0x64, 0xaa])));
        // The place of the header is beyond the end.
        assert!(!has_x86_header(&with(b"MZ", 0x3c, &[0xff; 4])));
        assert!(!has_x86_header(b"MZ"));
    }
}
