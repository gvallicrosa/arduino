//! Keeps the latest version of a small record in flash.
//!
//! Records are appended to one flash sector; when it is full the other one is erased and used.
//! That spreads the wear (one erase per `SLOTS` saves) and keeps the last record safe if the power
//! goes away halfway: a sector is only erased while the latest record is in the other one, and a
//! half-written record fails its checksum.

pub const SECTOR_SIZE: u32 = 4096;
/// Flash used, from the start of the area given to the store.
pub const AREA_SIZE: u32 = 2 * SECTOR_SIZE;
/// Bytes that can be saved.
pub const PAYLOAD: usize = 22;

/// Magic (2 bytes), payload, sequence number (u32 LE), CRC-32 of all that (u32 LE).
const SLOT_SIZE: usize = 32;
const SLOTS: u32 = SECTOR_SIZE / SLOT_SIZE as u32;
const MAGIC: [u8; 2] = *b"CL";
const SEQ_AT: usize = 2 + PAYLOAD;
const CRC_AT: usize = SEQ_AT + 4;
const _: () = assert!(CRC_AT + 4 == SLOT_SIZE);

/// Aligned because flash is read and written in words.
#[repr(align(4))]
pub struct Slot(pub [u8; SLOT_SIZE]);

/// The flash area, with offsets from its start. Erased bytes read as 0xff.
pub trait Flash {
    type Error;
    fn read(&mut self, offset: u32, slot: &mut Slot) -> Result<(), Self::Error>;
    /// Write a slot that is erased.
    fn write(&mut self, offset: u32, slot: &Slot) -> Result<(), Self::Error>;
    /// Erase the sector that starts at `offset`.
    fn erase(&mut self, offset: u32) -> Result<(), Self::Error>;
}

#[derive(Debug)]
pub enum SaveError<E> {
    Flash(E),
    /// The record doesn't read back as written.
    Verify,
}

impl<E> From<E> for SaveError<E> {
    fn from(e: E) -> Self {
        Self::Flash(e)
    }
}

pub struct Store<F> {
    flash: F,
    /// Sector with the latest record (0 or 1).
    sector: u32,
    /// Next slot to write in that sector, `SLOTS` when it is full.
    slot: u32,
    /// Sequence number of the latest record.
    seq: u32,
}

impl<F: Flash> Store<F> {
    /// Find the latest record. Whatever else is in the area is skipped.
    pub fn open(mut flash: F) -> Result<(Self, Option<[u8; PAYLOAD]>), F::Error> {
        let mut used = [0; 2]; // slots up to the last one that isn't erased, per sector
        let mut latest = None;
        let (mut sector, mut seq) = (0, 0);
        for s in 0..2 {
            for i in 0..SLOTS {
                let mut slot = Slot([0; SLOT_SIZE]);
                flash.read(offset(s, i), &mut slot)?;
                if slot.0 == [0xff; SLOT_SIZE] {
                    continue;
                }
                used[s as usize] = i + 1;
                if let Some((n, payload)) = decode(&slot)
                    && (latest.is_none() || n > seq)
                {
                    (sector, seq, latest) = (s, n, Some(payload));
                }
            }
        }
        Ok((Self { flash, sector, slot: used[sector as usize], seq }, latest))
    }

    /// Whether the next `save` has to erase a sector first, which takes much longer.
    pub fn save_erases(&self) -> bool {
        self.slot == SLOTS
    }

    pub fn save(&mut self, payload: &[u8; PAYLOAD]) -> Result<(), SaveError<F::Error>> {
        if self.slot == SLOTS {
            let next = 1 - self.sector;
            self.flash.erase(offset(next, 0))?;
            (self.sector, self.slot) = (next, 0);
        }
        let at = offset(self.sector, self.slot);
        // Used up even if the write fails: flash can't be written twice without erasing it.
        self.slot += 1;
        self.seq += 1;
        let slot = encode(self.seq, payload);
        self.flash.write(at, &slot)?;
        let mut check = Slot([0; SLOT_SIZE]);
        self.flash.read(at, &mut check)?;
        if check.0 == slot.0 { Ok(()) } else { Err(SaveError::Verify) }
    }
}

fn offset(sector: u32, slot: u32) -> u32 {
    sector * SECTOR_SIZE + slot * SLOT_SIZE as u32
}

fn encode(seq: u32, payload: &[u8; PAYLOAD]) -> Slot {
    let mut b = [0; SLOT_SIZE];
    b[..2].copy_from_slice(&MAGIC);
    b[2..SEQ_AT].copy_from_slice(payload);
    b[SEQ_AT..CRC_AT].copy_from_slice(&seq.to_le_bytes());
    let crc = crc32(&b[..CRC_AT]);
    b[CRC_AT..].copy_from_slice(&crc.to_le_bytes());
    Slot(b)
}

/// Sequence number and payload, `None` if it isn't a complete record.
fn decode(Slot(b): &Slot) -> Option<(u32, [u8; PAYLOAD])> {
    if b[..2] != MAGIC || b[CRC_AT..] != crc32(&b[..CRC_AT]).to_le_bytes() {
        return None;
    }
    let seq = u32::from_le_bytes(b[SEQ_AT..CRC_AT].try_into().ok()?);
    Some((seq, b[2..SEQ_AT].try_into().ok()?))
}

/// CRC-32 as in zip and Ethernet.
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |crc, &b| {
        (0..8).fold(crc ^ b as u32, |c, _| if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 })
    })
}
