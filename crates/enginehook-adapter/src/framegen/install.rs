//! Site rows of frame generation: every row is verified against the loaded
//! image and proves an address or an offset the seam reads. Nothing is patched.
//!
//! - `camera-record`: `movsxd rax,[index]; lea rcx,[table]; .. imul rax,rax,
//!   record; vmovaps xmm6,[rax+rcx+position]`; the position is the camera
//!   matrix's fourth row. The near and far distance, the field of view and the
//!   aspect at `perspective_at` are checked at every frame against what the
//!   title tells its upscaler.
//! - `drawing-index`: `mov eax,[index]; ret`, the index beside the first.
//! - `thread-marks` and `thread-choice`: the title's own choice between the two
//!   by the calling thread's flags: `test cl,6`, `test cl,20h`, and the
//!   offsets of both from the same object.
//! - `bars-shown`, `bars-upright` and `bars-across`: where the title draws the
//!   black bars of a cutscene: `cmp byte [flag],1; jne`, and for the two pairs
//!   the share of the picture each bar covers (`vmovss xmm,[share]`).

use enginehook_contract::refusal::Refusal;
use enginehook_seam::install::{self, Names};
use enginehook_seam::sitetable::{ImageIdentity, SiteEntry, SiteTable};

use super::{BarsAt, PLACES, Places, SEAM};

const ROWS: &str = include_str!("../../sites/framegen.toml");

const BAD_TABLE: Refusal = Refusal::new("frame-generation-site-table");
const BAD_IMAGE: Refusal = Refusal::new("frame-generation-image-mismatch");
const BAD_ROW: Refusal = Refusal::new("frame-generation-site-row");
const BAD_BYTES: Refusal = Refusal::new("frame-generation-site-bytes");
const REFUSALS: Names = Names { image: BAD_IMAGE, row: BAD_ROW, bytes: BAD_BYTES };

/// Bytes of a row of the camera matrix, and which row is the position.
const POSITION: usize = 3 * 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Record { index: usize, table: usize, record: usize, camera_at: usize, perspective_at: usize },
    Drawing { index: usize },
    Marks { flags_at: usize, mask: u32 },
    Choice { mask: u32, first_at: usize, drawing_at: usize },
    BarsShown { flag: usize },
    BarsUpright { flag: usize, share: usize },
    BarsAcross { flag: usize, share: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row<'a> {
    pub form: Form,
    pub rva: usize,
    pub bytes: &'a [u8],
}

fn number(entry: &SiteEntry, key: &str) -> Result<usize, Refusal> {
    entry.fields.get(key).and_then(|f| f.as_int()).and_then(|v| usize::try_from(v).ok()).ok_or(BAD_ROW)
}

fn dword(bytes: &[u8], at: usize) -> Option<i32> {
    bytes.get(at..at + 4)?.try_into().ok().map(i32::from_le_bytes)
}

/// What the displacement at `at` of the row's bytes reaches, the instruction
/// ending right behind it.
fn reached(rva: usize, bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(rva as i64 + at as i64 + 4 + i64::from(dword(bytes, at)?)).ok()
}

pub fn decode(entry: &SiteEntry) -> Result<Row<'_>, Refusal> {
    entry.verify().map_err(|_| BAD_ROW)?;
    let rva = entry.rva.and_then(|rva| usize::try_from(rva).ok()).ok_or(BAD_ROW)?;
    let bytes = &entry.bytes[..];
    let is = |at: usize, want: &[u8]| bytes.get(at..at + want.len()) == Some(want);
    let value = |at: usize| dword(bytes, at).and_then(|v| usize::try_from(v).ok());
    let (form, right) = match entry.fields.get("form").and_then(|f| f.as_str()) {
        Some("camera-record") => {
            let (index, table, record) = (number(entry, "index_rva")?, number(entry, "table_rva")?, number(entry, "record")?);
            let (camera_at, perspective_at) = (number(entry, "camera_at")?, number(entry, "perspective_at")?);
            let right = bytes.len() == 0x26
                && is(0, &[0x48, 0x63, 0x05])
                && reached(rva, bytes, 3) == Some(index)
                && is(7, &[0x48, 0x8D, 0x0D])
                && reached(rva, bytes, 10) == Some(table)
                && is(0x16, &[0x48, 0x69, 0xC0])
                && value(0x19) == Some(record)
                && is(0x1D, &[0xC5, 0xF8, 0x28, 0xB4, 0x08])
                && value(0x22) == Some(camera_at + POSITION)
                && perspective_at + 0x10 <= record;
            (Form::Record { index, table, record, camera_at, perspective_at }, right)
        }
        Some("drawing-index") => {
            let index = number(entry, "index_rva")?;
            (Form::Drawing { index }, bytes.len() == 7 && is(0, &[0x8B, 0x05]) && reached(rva, bytes, 2) == Some(index) && is(6, &[0xC3]))
        }
        Some("thread-marks") => {
            let (flags_at, mask) = (number(entry, "flags_at")?, number(entry, "mask")?);
            let right = bytes.len() == 9 && is(0, &[0x8B, 0x88]) && value(2) == Some(flags_at) && is(6, &[0xF6, 0xC1]) && usize::from(bytes[8]) == mask;
            (Form::Marks { flags_at, mask: mask as u32 }, right)
        }
        Some("thread-choice") => {
            let (mask, first_at, drawing_at) = (number(entry, "mask")?, number(entry, "first_at")?, number(entry, "drawing_at")?);
            // mov eax, first / test cl, mask / je over / mov eax, drawing.
            let right = bytes.len() == 15
                && is(0, &[0xB8])
                && value(1) == Some(first_at)
                && is(5, &[0xF6, 0xC1])
                && usize::from(bytes[7]) == mask
                && is(8, &[0x74, 0x05, 0xB8])
                && value(11) == Some(drawing_at);
            (Form::Choice { mask: mask as u32, first_at, drawing_at }, right)
        }
        Some(form @ ("bars-shown" | "bars-upright" | "bars-across")) => {
            let flag = number(entry, "flag_rva")?;
            // The compared byte stands behind the displacement.
            let asked = is(0, &[0x80, 0x3D]) && reached(rva, bytes, 2).map(|at| at + 1) == Some(flag) && is(6, &[0x01]);
            if form == "bars-shown" {
                (Form::BarsShown { flag }, bytes.len() == 9 && asked && is(7, &[0x74]))
            } else {
                let (share, share_at) = (number(entry, "share_rva")?, number(entry, "share_at")?);
                let read = share_at >= 9
                    && bytes.len() == share_at + 8
                    && is(share_at, &[0xC5, 0xFA, 0x10])
                    // Any register, from a displacement alone.
                    && bytes[share_at + 3] & 0xC7 == 0x05
                    && reached(rva, bytes, share_at + 4) == Some(share);
                let upright = form == "bars-upright";
                (if upright { Form::BarsUpright { flag, share } } else { Form::BarsAcross { flag, share } }, asked && is(7, &[0x75]) && read)
            }
        }
        _ => return Err(BAD_ROW),
    };
    if right { Ok(Row { form, rva, bytes }) } else { Err(BAD_ROW) }
}

/// The places of a whole table, in RVAs: each row once, and the two indices as
/// far apart as the title's choice has them.
fn places(rows: &[Row<'_>]) -> Result<Places, Refusal> {
    let (mut record, mut drawing, mut marks, mut choice) = (None, None, None, None);
    let (mut shown, mut upright, mut across) = (None, None, None);
    for row in rows {
        let slot = match row.form {
            Form::Record { .. } => &mut record,
            Form::Drawing { .. } => &mut drawing,
            Form::Marks { .. } => &mut marks,
            Form::Choice { .. } => &mut choice,
            Form::BarsShown { .. } => &mut shown,
            Form::BarsUpright { .. } => &mut upright,
            Form::BarsAcross { .. } => &mut across,
        };
        if slot.replace(row.form).is_some() {
            return Err(BAD_ROW);
        }
    }
    let (
        Some(Form::Record { index, table, record, camera_at, perspective_at }),
        Some(Form::Drawing { index: drawing }),
        Some(Form::Marks { flags_at, mask }),
        Some(Form::Choice { mask: other, first_at, drawing_at }),
        Some(Form::BarsShown { flag: shown }),
        Some(Form::BarsUpright { flag: upright, share: height }),
        Some(Form::BarsAcross { flag: across, share: width }),
    ) = (record, drawing, marks, choice, shown, upright, across)
    else {
        return Err(BAD_ROW);
    };
    if drawing.checked_sub(index) != drawing_at.checked_sub(first_at) {
        return Err(BAD_ROW);
    }
    Ok(Places { index: [index, drawing], table, record, camera_at, perspective_at, flags_at, mask: mask | other, bars: BarsAt { shown, upright: [upright, height], across: [across, width] } })
}

/// Reads the seam's places off the image at `image_base`.
pub fn install(image_base: usize, observed: &ImageIdentity) -> Result<(), Refusal> {
    let table = SiteTable::parse(ROWS).map_err(|_| BAD_TABLE)?;
    let _ = PLACES.set(install_places(&table, image_base, observed)?);
    Ok(())
}

/// [`install`] over a given table: the places, absolute.
pub(super) fn install_places(table: &SiteTable, image_base: usize, observed: &ImageIdentity) -> Result<Places, Refusal> {
    let rows: Vec<Row<'_>> = install::rows(table, observed, &[SEAM], REFUSALS, decode)?;
    let places = places(&rows)?;
    // SAFETY: a caller-supplied loaded image; the span is the row's bytes.
    unsafe { install::live(image_base, rows.iter().map(|row| (row.rva, row.bytes)), REFUSALS) }?;
    Ok(Places { index: places.index.map(|at| at + image_base), table: places.table + image_base, bars: places.bars.behind(image_base), ..places })
}

/// Offline audit of the compiled-in rows against `image` (read-only).
pub fn audit(image: &[u8], observed: &ImageIdentity) -> crate::audit::Audit {
    let Ok(table) = SiteTable::parse(ROWS) else {
        return crate::audit::Audit::refused("frame-generation", BAD_TABLE);
    };
    crate::audit::run(
        "frame-generation",
        &table,
        image,
        observed,
        &[SEAM],
        REFUSALS,
        decode,
        |row| (row.rva, row.bytes.len(), false),
        |rows| places(rows).map(|_| ()),
    )
}

/// The compiled-in rows (tests).
#[cfg(test)]
pub(super) fn rows_text() -> &'static str {
    ROWS
}
