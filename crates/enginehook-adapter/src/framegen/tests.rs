use enginehook_seam::sitetable::SiteTable;

use super::install::{decode, install_places, rows_text};
use super::*;

fn table() -> SiteTable {
    SiteTable::parse(rows_text()).expect("the rows parse")
}

/// An image of zeroes with the rows' bytes at their places.
fn image(table: &SiteTable) -> Vec<u8> {
    let end = table.sites.iter().map(|row| row.rva.unwrap() as usize + row.bytes.len()).max().unwrap();
    let mut image = vec![0u8; end];
    for row in &table.sites {
        let at = row.rva.unwrap() as usize;
        image[at..at + row.bytes.len()].copy_from_slice(&row.bytes);
    }
    image
}

#[test]
fn the_rows_prove_where_the_cameras_are() {
    let table = table();
    assert!(table.verify_sites().is_empty());
    let image = image(&table);
    let base = image.as_ptr() as usize;
    let places = install_places(&table, base, &table.image).expect("the rows are the image's");
    assert_eq!(
        places,
        Places {
            index: [base + 0xa210d10, base + 0xa210d14],
            table: base + 0xa94bbb0,
            record: 0x730,
            camera_at: 0xc0,
            perspective_at: 0x6d0,
            flags_at: 0x12d8,
            mask: 0x26,
            bars: BarsAt { shown: base + 0x8d7aaa1, upright: [base + 0x8d7aaad, base + 0x8d7aaa4], across: [base + 0x8d7aaac, base + 0x8d7aaa8] },
        }
    );
}

#[test]
fn the_bars_are_those_the_title_draws() {
    // As the title keeps them: opacity, shown, height, width, sides, top and bottom.
    let read = |shown: u8, across: u8, upright: u8| {
        let mut kept = [0u8; 14];
        (kept[1], kept[12], kept[13]) = (shown, across, upright);
        kept[4..8].copy_from_slice(&0.0407f32.to_le_bytes());
        kept[8..12].copy_from_slice(&0.125f32.to_le_bytes());
        let kept = Box::new(Aligned(kept));
        let base = (&raw const *kept) as usize;
        // SAFETY: the places are inside `kept`.
        unsafe { BarsAt { shown: 1, upright: [13, 4], across: [12, 8] }.behind(base).read() }
    };
    #[repr(align(16))]
    struct Aligned(#[allow(dead_code)] [u8; 14]);
    assert_eq!(read(1, 0, 1), Bars { upright: 0.0407, across: 0.0 });
    assert_eq!(read(1, 1, 0), Bars { upright: 0.0, across: 0.125 });
    assert_eq!(read(0, 1, 1), Bars::default(), "kept, but not shown");
}

#[test]
fn another_image_other_bytes_or_other_numbers_are_refused() {
    let table = table();
    let mut image = image(&table);
    let mut other = table.image.clone();
    other.blake3 = "0".repeat(64);
    let name = |answer: Result<Places, enginehook_contract::refusal::Refusal>| answer.unwrap_err().name();
    assert_eq!(name(install_places(&table, image.as_ptr() as usize, &other)), "frame-generation-image-mismatch");
    image[0x2372336] = 0x90;
    assert_eq!(name(install_places(&table, image.as_ptr() as usize, &table.image)), "frame-generation-site-bytes");
    for (old, new) in [
        ("record = 0x730", "record = 0x720"),
        ("camera_at = 0xc0", "camera_at = 0xd0"),
        ("index_rva = 0xa210d14", "index_rva = 0xa210d18"),
        ("mask = 0x20", "mask = 0x40"),
        ("flags_at = 0x12d8", "flags_at = 0x12dc"),
    ] {
        let text = rows_text().replacen(old, new, 1);
        assert_ne!(text, rows_text(), "{old}");
        let table = SiteTable::parse(&text).expect("parses");
        assert!(table.sites.iter().any(|row| decode(row).is_err()), "{new} is taken");
    }
}

#[test]
fn a_thread_that_draws_has_the_drawing_index() {
    const RECORD: usize = 0x730;
    let mut records = vec![0f32; 3 * RECORD / 4];
    for n in 0..3 {
        let record = &mut records[n * RECORD / 4..];
        record[0xC0 / 4 + 12] = n as f32;
        record[0x6D0 / 4..][..4].copy_from_slice(&[0.15, 10000.0, 50.0, 1.5]);
    }
    let mut index = [1i32, 2];
    let mut tls = [0u32; 4];
    let read = |index: &[i32; 2], tls: &[u32; 4]| {
        let places = Places {
            index: [&raw const index[0] as usize, &raw const index[1] as usize],
            table: records.as_ptr() as usize,
            record: RECORD,
            camera_at: 0xC0,
            perspective_at: 0x6D0,
            flags_at: 8,
            mask: 0x26,
            bars: BarsAt { shown: 0, upright: [0; 2], across: [0; 2] },
        };
        // SAFETY: the test's own memory at every place.
        unsafe { camera(&places, tls.as_ptr() as usize) }
    };
    let at = |camera: Option<Camera>| camera.map(|c| (c.axes[3][0], c.near, c.far, c.angle, c.aspect));
    assert_eq!(at(read(&index, &tls)), Some((1.0, 0.15, 10000.0, 50.0, 1.5)));
    for mark in [0x2, 0x4, 0x20] {
        tls[2] = mark;
        assert_eq!(at(read(&index, &tls)).map(|c| c.0), Some(2.0), "{mark:#x}");
    }
    tls[2] = 0x1;
    assert_eq!(at(read(&index, &tls)).map(|c| c.0), Some(1.0));
    for wrong in [-1, RECORDS] {
        index[0] = wrong;
        assert_eq!(read(&index, &tls), None);
    }
}

#[test]
fn the_depth_and_the_motion_are_read_where_the_sdk_has_them() {
    let mut desc = [0u8; DISPATCH_UPSCALE_SIZE];
    for (index, pointer, state) in [(DEPTH, 0x1122_3344_5566usize, 4u32), (MOTION, 0x7788_99AA, 12)] {
        let at = 0x18 + index * 0x30;
        desc[at..at + 8].copy_from_slice(&pointer.to_le_bytes());
        desc[at + 0x28..at + 0x2C].copy_from_slice(&state.to_le_bytes());
    }
    assert_eq!((resource(&desc, DEPTH), resource(&desc, MOTION)), ((0x1122_3344_5566, 4), (0x7788_99AA, 12)));
}
