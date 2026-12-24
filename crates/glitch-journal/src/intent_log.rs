use crate::{Binding, Error, Intent, Market, Side};
use glitch_num::Dec;
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const RECORD_BYTES: usize = 256;
pub const MAX_CAPACITY: u64 = 1 << 20;
const HEADER_MAGIC: &[u8; 4] = b"GJIL";
const RECORD_MAGIC: &[u8; 4] = b"GJIR";
const VERSION: u32 = 2;
const ID_BYTES: usize = 16;
const BODY: usize = RECORD_BYTES - 4;

pub struct IntentLog {
    file: File,
    binding: Binding,
    id: [u8; ID_BYTES],
    capacity: u64,
    intents: Vec<Intent>,
    ids: HashSet<String>,
    projected: usize,
    uncertain: bool,
}

impl IntentLog {
    pub fn create(path: &Path, binding: &Binding, capacity: u64) -> Result<Self, Error> {
        if capacity == 0 || capacity > MAX_CAPACITY {
            return Err(Error::InvalidInput);
        }
        let mut id = [0; ID_BYTES];
        getrandom::fill(&mut id).map_err(std::io::Error::other)?;
        let mut header = Writer::new(HEADER_MAGIC);
        header.bytes(&VERSION.to_le_bytes());
        header.bytes(&capacity.to_le_bytes());
        header.bytes(&id);
        header.bytes(&[market_code(binding.market())]);
        header.text(binding.network())?;
        header.text(binding.account())?;
        let header = header.finish();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        lock(&file)?;
        let mut out = BufWriter::new(&file);
        out.write_all(&header)?;
        for _ in 0..capacity {
            out.write_all(&[0; RECORD_BYTES])?;
        }
        out.flush()?;
        drop(out);
        file.sync_all()?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()?;
        Ok(Self {
            file,
            binding: binding.clone(),
            id,
            capacity,
            intents: Vec::new(),
            ids: HashSet::new(),
            projected: 0,
            uncertain: false,
        })
    }

    pub fn open(path: &Path, binding: &Binding) -> Result<Self, Error> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        lock(&file)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let (slots, remainder) = bytes.as_chunks::<RECORD_BYTES>();
        let (header, slots) = slots.split_first().ok_or(Error::Format)?;
        let mut header = Reader::new(header, HEADER_MAGIC).ok_or(Error::Format)?;
        if !remainder.is_empty() {
            return Err(Error::Format);
        }
        if header.u32()? != VERSION {
            return Err(Error::Format);
        }
        let capacity = header.u64()?;
        if capacity != slots.len() as u64 {
            return Err(Error::Format);
        }
        let id = header.array()?;
        let saved = (header.u8()?, header.text()?, header.text()?);
        if saved
            != (
                market_code(binding.market()),
                binding.network(),
                binding.account(),
            )
        {
            return Err(Error::Binding);
        }
        let mut intents = Vec::new();
        let mut ids = HashSet::new();
        let mut ended = false;
        for (index, slot) in slots.iter().enumerate() {
            if slot.iter().all(|&byte| byte == 0) {
                ended = true;
                continue;
            }
            let mut record = Reader::new(slot, RECORD_MAGIC).ok_or(Error::TornRecord)?;
            if ended || record.u64()? != index as u64 {
                return Err(Error::Format);
            }
            let intent = decode(&mut record)?;
            if !ids.insert(intent.client_id().to_owned()) {
                return Err(Error::Format);
            }
            intents.push(intent);
        }
        Ok(Self {
            file,
            binding: binding.clone(),
            id,
            capacity,
            intents,
            ids,
            projected: 0,
            uncertain: false,
        })
    }

    pub fn append(&mut self, intent: &Intent) -> Result<(), Error> {
        if self.uncertain {
            return Err(Error::LogUncertain);
        }
        if self.ids.contains(intent.client_id()) {
            return Err(Error::Duplicate);
        }
        let index = self.intents.len() as u64;
        if index == self.capacity {
            return Err(Error::LogFull);
        }
        let mut record = Writer::new(RECORD_MAGIC);
        record.bytes(&index.to_le_bytes());
        record.bytes(&[
            u8::from(intent.side() == Side::Sell),
            u8::from(intent.reduce_only()),
        ]);
        record.text(intent.client_id())?;
        record.text(intent.instrument())?;
        record.text(&intent.price().to_canonical_string())?;
        record.text(&intent.quantity().to_canonical_string())?;
        let record = record.finish();
        self.uncertain = true;
        self.file
            .seek(SeekFrom::Start((index + 1) * RECORD_BYTES as u64))?;
        self.file.write_all(&record)?;
        self.file.sync_data()?;
        self.uncertain = false;
        self.ids.insert(intent.client_id().to_owned());
        self.intents.push(intent.clone());
        Ok(())
    }

    pub fn intents(&self) -> &[Intent] {
        &self.intents
    }

    pub fn contains(&self, client_id: &str) -> bool {
        self.ids.contains(client_id)
    }

    pub fn binding(&self) -> &Binding {
        &self.binding
    }

    pub(crate) fn id(&self) -> &[u8] {
        &self.id
    }

    pub(crate) fn mark_projected(&mut self) {
        self.projected = self.intents.len();
    }

    pub fn is_projected(&self) -> bool {
        self.projected == self.intents.len()
    }
}

fn lock(file: &File) -> Result<(), Error> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(Error::Locked),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn market_code(market: Market) -> u8 {
    match market {
        Market::Hyperliquid => 1,
        Market::Polymarket => 2,
    }
}

fn decode(record: &mut Reader<'_>) -> Result<Intent, Error> {
    let side = match record.u8()? {
        0 => Side::Buy,
        1 => Side::Sell,
        _ => return Err(Error::Format),
    };
    let reduce_only = match record.u8()? {
        0 => false,
        1 => true,
        _ => return Err(Error::Format),
    };
    let client_id = record.text()?;
    let instrument = record.text()?;
    let price = Dec::parse(record.text()?).map_err(|_| Error::Format)?;
    let quantity = Dec::parse(record.text()?).map_err(|_| Error::Format)?;
    if record.rest.iter().any(|&byte| byte != 0) {
        return Err(Error::Format);
    }
    Intent::new(client_id, instrument, side, price, quantity, reduce_only)
        .map_err(|_| Error::Format)
}

struct Writer(Vec<u8>);

impl Writer {
    fn new(magic: &[u8; 4]) -> Self {
        let mut bytes = Vec::with_capacity(RECORD_BYTES);
        bytes.extend_from_slice(magic);
        Self(bytes)
    }

    fn bytes(&mut self, value: &[u8]) {
        self.0.extend_from_slice(value);
    }

    fn text(&mut self, value: &str) -> Result<(), Error> {
        let len = u8::try_from(value.len()).map_err(|_| Error::InvalidInput)?;
        if self.0.len() + 1 + value.len() > BODY {
            return Err(Error::InvalidInput);
        }
        self.0.push(len);
        self.0.extend_from_slice(value.as_bytes());
        Ok(())
    }

    fn finish(mut self) -> [u8; RECORD_BYTES] {
        self.0.resize(BODY, 0);
        let checksum = crc32(&self.0);
        let mut record = [0; RECORD_BYTES];
        record[..BODY].copy_from_slice(&self.0);
        record[BODY..].copy_from_slice(&checksum.to_le_bytes());
        record
    }
}

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(slot: &'a [u8; RECORD_BYTES], magic: &[u8; 4]) -> Option<Self> {
        let (body, checksum) = slot.split_last_chunk::<4>()?;
        let rest = body.strip_prefix(magic)?;
        (crc32(body).to_le_bytes() == *checksum).then_some(Self { rest })
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
        if len > self.rest.len() {
            return Err(Error::Format);
        }
        let (value, rest) = self.rest.split_at(len);
        self.rest = rest;
        Ok(value)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (value, rest) = self.rest.split_first_chunk::<N>().ok_or(Error::Format)?;
        self.rest = rest;
        Ok(*value)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn text(&mut self) -> Result<&'a str, Error> {
        let len = usize::from(self.u8()?);
        std::str::from_utf8(self.take(len)?).map_err(|_| Error::Format)
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::expect_used,
        reason = "test failures should identify their assertion"
    )]

    use super::IntentLog;
    use crate::{Binding, Error, Intent, Market, Side};
    use glitch_num::Dec;
    use std::fs::File;

    fn order(id: &str) -> Intent {
        let price = Dec::parse("100.01").expect("price");
        let quantity = Dec::parse("0.001").expect("quantity");
        Intent::new(id, "BTC", Side::Buy, price, quantity, false).expect("test intent")
    }

    #[test]
    fn failed_write_blocks_appends_until_reopen() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("intent.log");
        let binding = Binding::new(Market::Hyperliquid, "testnet", "dedicated account")?;
        let mut log = IntentLog::create(&path, &binding, 4)?;
        log.append(&order("client-1"))?;
        log.file = File::open(&path)?;
        assert!(matches!(log.append(&order("client-2")), Err(Error::Io(_))));
        for id in ["client-2", "client-3"] {
            assert!(matches!(log.append(&order(id)), Err(Error::LogUncertain)));
        }
        assert_eq!(log.intents().len(), 1);
        drop(log);
        let mut log = IntentLog::open(&path, &binding)?;
        log.append(&order("client-2"))?;
        let ids: Vec<_> = log.intents().iter().map(Intent::client_id).collect();
        assert_eq!(ids, ["client-1", "client-2"]);
        Ok(())
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(super::crc32(b"123456789"), 0xCBF4_3926);
    }
}
