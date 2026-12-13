//! IT pattern decoder — unpacks the run-length-coded pattern bytes
//! into a `Pattern` of `TrackImportUnit`s. Handles the channel
//! "last-state" registers IT uses to omit unchanged columns and
//! the `mask` byte that toggles note/instrument/vol/effect on a
//! per-cell basis.

use alloc::vec;
use alloc::vec::Vec;

use crate::core::cell_note::CellNote;
use crate::tracker::import::bin_reader::ImportError;
use crate::tracker::import::patternslot::PatternSlot;

/// Sentinel placed in `PatternSlot::volume` for cells whose IT
/// channel-mask omits both bit 0x04 ("read vol-col byte") and 0x40
/// ("reuse last vol-col"). 0xFF is outside every valid IT vol-column
/// byte (highest legal value is 212).
///
/// We need an explicit sentinel because IT vol-column `0` is itself
/// a real command (set per-note volume to 0). Without one, "no
/// vol-col" and "explicit silence" both end up as `slot.volume == 0`
/// and the parser cannot tell them apart.
pub(crate) const NO_VOL_COL: u8 = 0xFF;

/// Structure representing a pattern in a musical tracker format.
/// Note: The entire `Pattern` struct is limited to a maximum size of 0xFFFF (64 kilobytes).
#[derive(Debug, Default)]
pub struct ItPattern {
    /// Length of the packed data in bytes.
    /// Length: 2 bytes
    pattern_length: u16,

    /// Number of rows in the pattern.
    /// Length: 2 bytes (signed)
    /// - IT format allows between 32 and 200 rows.
    /// - OpenMPT may support a larger row count.
    row_count: i16,

    /// Reserved bytes for future use.
    /// Length: 4 bytes
    reserved: u32,

    /// Packed data of the pattern.
    /// Length: Defined by `pattern_length`
    packed_data: Vec<u8>,
}

impl ItPattern {
    pub fn load(source: &[u8]) -> Result<Self, ImportError> {
        let mut data = source;

        if data.len() < 8 {
            return Err(ImportError::UnexpectedEof);
        }

        let pattern_length: u16 = u16::from_le_bytes(data[0..2].try_into().unwrap());
        let row_count: i16 = i16::from_le_bytes(data[2..4].try_into().unwrap());
        let reserved: u32 = u32::from_le_bytes(data[4..8].try_into().unwrap());

        data = &data[8..];

        if data.len() < pattern_length as usize {
            return Err(ImportError::UnexpectedEof);
        }

        if pattern_length == 0 {
            return Ok(Self {
                pattern_length,
                row_count,
                reserved,
                packed_data: vec![],
            });
        }

        Ok(Self {
            pattern_length,
            row_count,
            reserved,
            packed_data: data[..pattern_length as usize].to_vec(),
        })
    }

    /// The highest channel with data in this pattern, plus one (0: none).
    /// A channel counts once its mask carries a note, an instrument, a
    /// volume or an effect, whether given or "the last one" — as
    /// OpenMPT counts the channels of an IT file (`Load_it.cpp`).
    pub fn used_channels(&self) -> usize {
        const SKIP: [usize; 16] = [0, 1, 1, 2, 1, 2, 2, 3, 2, 3, 3, 4, 3, 4, 4, 5];
        let d = &self.packed_data;
        let rows = self.row_count.max(0) as usize;
        let mut masks = [0u8; 128];
        let (mut used, mut row, mut i) = (0, 0, 0);
        while row < rows && i < d.len() {
            let b = d[i];
            i += 1;
            if b == 0 {
                row += 1;
                continue;
            }
            let ch = ((b & 0x7F) as usize).saturating_sub(1);
            if b & 0x80 != 0 {
                let Some(&m) = d.get(i) else { break };
                masks[ch] = m;
                i += 1;
            }
            let m = masks[ch] & 0x0F;
            if m != 0 {
                if ch < 64 {
                    used = used.max(ch + 1);
                }
                i += SKIP[m as usize];
            }
        }
        used
    }

    /// One past the highest channel `unpack` puts data in (a note, an
    /// instrument, a volume or an effect, given or "the last one"), with its
    /// own reading of the channel byte (`(mask - 1) & 63`).
    pub fn written_channels(&self) -> usize {
        const SKIP: [usize; 16] = [0, 1, 1, 2, 1, 2, 2, 3, 2, 3, 3, 4, 3, 4, 4, 5];
        let d = &self.packed_data;
        let rows = self.row_count.max(0) as usize;
        let mut masks = [0u8; 64];
        let (mut written, mut row, mut i) = (0, 0, 0);
        while row < rows && i < d.len() {
            let b = d[i];
            i += 1;
            if b == 0 {
                row += 1;
                continue;
            }
            let ch = ((b - 1) & 63) as usize;
            if b & 0x80 != 0 {
                let Some(&m) = d.get(i) else { break };
                masks[ch] = m;
                i += 1;
            }
            let m = masks[ch];
            if m != 0 {
                written = written.max(ch + 1);
            }
            i += SKIP[(m & 0x0F) as usize];
        }
        written
    }

    pub fn unpack(&self) -> Result<Vec<Vec<PatternSlot>>, ImportError> {
        self.unpack_to(64)
    }

    /// [`Self::unpack`] with rows of `width` channels (at most 64): the
    /// channels from `width` on must carry nothing ([`Self::written_channels`]).
    pub fn unpack_to(&self, width: usize) -> Result<Vec<Vec<PatternSlot>>, ImportError> {
        let width = width.min(64);
        if self.row_count <= 0 {
            return Ok(vec![]);
        }
        // Every cell that doesn't carry an explicit vol-col
        // (channel mask bits 0x04 + 0x40 both clear) must be
        // tagged with `NO_VOL_COL` rather than 0 — IT vol-column 0
        // is itself a valid command (per-note volume = 0).
        let no_vol_default = PatternSlot {
            volume: NO_VOL_COL,
            ..PatternSlot::default()
        };
        let mut result = vec![vec![no_vol_default; width]; self.row_count as usize];
        let mut last_mask_vars = [0u8; 64];
        // Per-channel last-READ values. ITTECH specifies that the
        // "use last <field> for channel" mask bits (0x10 note, 0x20
        // instrument, 0x40 volume, 0x80 effect) consult the last
        // value the channel actually RECEIVED FROM THE FILE — not
        // the last populated value in any particular row. Populating
        // from the previous row's slot (as a naive implementation
        // might) breaks the chain the first time the channel is
        // absent from a row, because that row's slot stays at
        // PatternSlot::default().
        let mut last_note = [CellNote::Empty; 64];
        let mut last_instrument: [Option<usize>; 64] = [None; 64];
        let mut last_volume = [NO_VOL_COL; 64];
        let mut last_effect_type = [0u8; 64];
        let mut last_effect_parameter = [0u8; 64];
        let mut data_iter = self.packed_data.iter();

        for row_slots in result.iter_mut() {
            let mut channel_mask = match data_iter.next() {
                Some(&mask) => mask,
                None => break,
            };

            while channel_mask > 0 {
                let channel = (channel_mask - 1) & 63;
                let ch = channel as usize;

                let mask_variable = if channel_mask & 0x80 != 0 {
                    let var = *data_iter.next().ok_or(ImportError::UnexpectedEof)?;
                    last_mask_vars[ch] = var;
                    var
                } else {
                    last_mask_vars[ch]
                };

                let mut slot = no_vol_default;

                if mask_variable & 0x01 != 0 {
                    // `CellNote::from_byte` handles every valid IT
                    // note byte plus the OpenMPT-style 120..=252
                    // bytes that schism treats as NOTE_FADE
                    // (`fmt/it.c:284`). No need for a manual
                    // try_into-then-map step.
                    let n = *data_iter.next().ok_or(ImportError::UnexpectedEof)?;
                    let note = CellNote::from_byte(n);
                    slot.note = note;
                    last_note[ch] = note;
                } else if mask_variable & 0x10 != 0 {
                    slot.note = last_note[ch];
                }

                if mask_variable & 0x02 != 0 {
                    let instr = *data_iter.next().ok_or(ImportError::UnexpectedEof)?;
                    let instr_idx = if instr != 0 {
                        Some(instr as usize - 1)
                    } else {
                        None
                    };
                    slot.instrument = instr_idx;
                    last_instrument[ch] = instr_idx;
                } else if mask_variable & 0x20 != 0 {
                    slot.instrument = last_instrument[ch];
                }

                if mask_variable & 0x04 != 0 {
                    let vol = *data_iter.next().ok_or(ImportError::UnexpectedEof)?;
                    slot.volume = vol;
                    last_volume[ch] = vol;
                } else if mask_variable & 0x40 != 0 {
                    slot.volume = last_volume[ch];
                }

                if mask_variable & 0x08 != 0 {
                    let et = *data_iter.next().ok_or(ImportError::UnexpectedEof)?;
                    let ep = *data_iter.next().ok_or(ImportError::UnexpectedEof)?;
                    slot.effect_type = et;
                    slot.effect_parameter = ep;
                    last_effect_type[ch] = et;
                    last_effect_parameter[ch] = ep;
                } else if mask_variable & 0x80 != 0 {
                    slot.effect_type = last_effect_type[ch];
                    slot.effect_parameter = last_effect_parameter[ch];
                }

                if let Some(cell) = row_slots.get_mut(ch) {
                    *cell = slot;
                }

                channel_mask = match data_iter.next() {
                    Some(&mask) => mask,
                    None => break,
                };
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod used_channels_tests {
    use super::*;

    #[test]
    fn counts_the_highest_channel_with_data() {
        // row 0: channel 2 (mask: note), C-5; channel 5 (mask: none: an
        // empty cell); row 1: channel 2 again with its last mask
        let data = [
            0x83, 0x01, 60, //
            0x86, 0x00, //
            0x00, //
            0x03, 61, //
            0x00,
        ];
        let mut raw = alloc::vec![0u8; 8];
        raw[0..2].copy_from_slice(&(data.len() as u16).to_le_bytes());
        raw[2..4].copy_from_slice(&2i16.to_le_bytes());
        raw.extend_from_slice(&data);
        let p = ItPattern::load(&raw).unwrap();
        assert_eq!(p.used_channels(), 3);
        assert_eq!(ItPattern::default().used_channels(), 0);
    }
}
