use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

use crate::{FORMAT_VERSION, Header, MAGIC, MAX_BLOCK, Record, Result, TRAILER_LEN, TRAILER_MAGIC, TrafficError};

/// Reads a finished traffic file.
pub struct TrafficReader<R: Read + Seek> {
    inner: R,
    header: Header,
    index: Vec<(u64, u64)>,
    /// Offset of the index block: data blocks end here.
    data_end: u64,
    file_len: u64,
}

impl<R: Read + Seek> TrafficReader<R> {
    pub fn open(mut inner: R) -> Result<Self> {
        let file_len = inner.seek(SeekFrom::End(0))?;
        inner.seek(SeekFrom::Start(0))?;
        let mut magic = [0u8; 8];
        if inner.read_exact(&mut magic).is_err() || &magic != MAGIC {
            return Err(TrafficError::BadMagic);
        }
        if file_len < MAGIC.len() as u64 + TRAILER_LEN {
            return Err(TrafficError::Unfinished);
        }
        inner.seek(SeekFrom::Start(file_len - TRAILER_LEN))?;
        let mut trailer = [0u8; 16];
        inner.read_exact(&mut trailer)?;
        if &trailer[8..] != TRAILER_MAGIC {
            return Err(TrafficError::Unfinished);
        }
        let data_end = u64::from_le_bytes(trailer[..8].try_into().expect("8 bytes"));
        if data_end < MAGIC.len() as u64 || data_end >= file_len - TRAILER_LEN {
            return Err(TrafficError::Corrupt(format!("index offset {data_end} out of range")));
        }

        let (index_records, _) = read_block(&mut inner, data_end, file_len)?;
        let index = match index_records.into_iter().next() {
            Some(Record::Index { offsets }) => offsets,
            _ => return Err(TrafficError::Corrupt("index block holds no Index record".into())),
        };

        let first = index.first().ok_or(TrafficError::MissingHeader)?.1;
        let (first_records, _) = read_block(&mut inner, first, data_end)?;
        let header = match first_records.into_iter().next() {
            Some(Record::Header(h)) => h,
            _ => return Err(TrafficError::MissingHeader),
        };
        if header.version > FORMAT_VERSION {
            return Err(TrafficError::UnsupportedVersion(header.version));
        }
        Ok(TrafficReader { inner, header, index, data_end, file_len })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// (time of first record, byte offset) per data block.
    pub fn index(&self) -> &[(u64, u64)] {
        &self.index
    }

    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Every record after the header, in file order.
    pub fn records(&mut self) -> Records<'_, R> {
        Records { reader: self, block: 0, buf: VecDeque::new(), skip_before: None }
    }

    /// Records from time `t` on: starts at the block that contains `t` and drops records before the first timed
    /// record at or after `t`.
    pub fn records_from(&mut self, t: u64) -> Records<'_, R> {
        let block = match self.index.partition_point(|(bt, _)| *bt <= t) {
            0 => 0,
            k => k - 1,
        };
        Records { reader: self, block, buf: VecDeque::new(), skip_before: Some(t) }
    }
}

/// Iterator over records. Yields an error once and then stops if a block is damaged.
pub struct Records<'a, R: Read + Seek> {
    reader: &'a mut TrafficReader<R>,
    block: usize,
    buf: VecDeque<Record>,
    skip_before: Option<u64>,
}

impl<R: Read + Seek> Iterator for Records<'_, R> {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(rec) = self.buf.pop_front() {
                if matches!(rec, Record::Header(_) | Record::Index { .. }) {
                    continue;
                }
                if let Some(t0) = self.skip_before {
                    match rec.t() {
                        Some(t) if t >= t0 => self.skip_before = None,
                        _ => continue,
                    }
                }
                return Some(Ok(rec));
            }
            if self.block >= self.reader.index.len() {
                return None;
            }
            let offset = self.reader.index[self.block].1;
            let end = self.reader.data_end;
            self.block += 1;
            match read_block(&mut self.reader.inner, offset, end) {
                Ok((records, _)) => self.buf.extend(records),
                Err(e) => {
                    self.block = self.reader.index.len();
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Read and decode the block at `offset`, which must end at or before `limit`. Returns its records and the offset
/// just past it.
fn read_block<R: Read + Seek>(r: &mut R, offset: u64, limit: u64) -> Result<(Vec<Record>, u64)> {
    r.seek(SeekFrom::Start(offset))?;
    let mut head = [0u8; 8];
    r.read_exact(&mut head)?;
    let clen = u32::from_le_bytes(head[..4].try_into().expect("4 bytes"));
    let rlen = u32::from_le_bytes(head[4..].try_into().expect("4 bytes"));
    if clen > MAX_BLOCK || rlen > MAX_BLOCK || offset + 8 + clen as u64 > limit {
        return Err(TrafficError::Corrupt(format!("block at {offset} has an impossible length")));
    }
    let mut compressed = vec![0u8; clen as usize];
    r.read_exact(&mut compressed)?;
    let raw = zstd::bulk::decompress(&compressed, rlen as usize)
        .map_err(|e| TrafficError::Corrupt(format!("block at {offset}: {e}")))?;
    if raw.len() != rlen as usize {
        return Err(TrafficError::Corrupt(format!("block at {offset} decompressed to the wrong length")));
    }
    let mut records = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        if i + 4 > raw.len() {
            return Err(TrafficError::Corrupt(format!("block at {offset}: truncated record length")));
        }
        let len = u32::from_le_bytes(raw[i..i + 4].try_into().expect("4 bytes")) as usize;
        i += 4;
        if i + len > raw.len() {
            return Err(TrafficError::Corrupt(format!("block at {offset}: truncated record")));
        }
        records.push(postcard::from_bytes(&raw[i..i + len])?);
        i += len;
    }
    Ok((records, offset + 8 + clen as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CaptureSource, Engine, ResultSummary, TrafficWriter, WriterOptions};
    use std::collections::BTreeMap;
    use std::io::Cursor;

    fn header() -> Record {
        Record::Header(Header {
            version: FORMAT_VERSION,
            engine: Engine::MySql,
            server_version: "8.0.40".into(),
            source: CaptureSource::GeneralLog,
            started_at: 1_700_000_000_000_000_000,
            snapshot_ref: None,
            server_vars: BTreeMap::from([("sql_mode".into(), "STRICT_TRANS_TABLES".into())]),
        })
    }

    fn query(i: u32) -> Record {
        Record::Query {
            sid: i % 7,
            seq: i,
            t: u64::from(i) * 1_000,
            dur: 12,
            sql: format!("SELECT * FROM t WHERE id = {i}"),
            result: ResultSummary::Unknown,
        }
    }

    fn file(n: u32, block: usize) -> Vec<u8> {
        let mut w = TrafficWriter::with_options(Vec::new(), WriterOptions { block_records: block, level: 3 }).unwrap();
        w.write(&header()).unwrap();
        for i in 0..n {
            w.write(&query(i)).unwrap();
        }
        w.finish().unwrap()
    }

    #[test]
    fn round_trip() {
        let bytes = file(10_000, 500);
        let mut r = TrafficReader::open(Cursor::new(bytes)).unwrap();
        assert_eq!(r.header().server_version, "8.0.40");
        assert!(r.index().len() > 10);
        let got: Vec<Record> = r.records().map(|x| x.unwrap()).collect();
        assert_eq!(got.len(), 10_000);
        assert_eq!(got[1234], query(1234));
    }

    #[test]
    fn seek_by_time() {
        let bytes = file(10_000, 500);
        let mut r = TrafficReader::open(Cursor::new(bytes)).unwrap();
        let first = r.records_from(7_777_000).next().unwrap().unwrap();
        assert_eq!(first, query(7777));
        let past_end = r.records_from(u64::MAX).next();
        assert!(past_end.is_none());
    }

    #[test]
    fn header_only_file() {
        let bytes = file(0, 10);
        let mut r = TrafficReader::open(Cursor::new(bytes)).unwrap();
        assert_eq!(r.records().count(), 0);
    }

    #[test]
    fn rejects_missing_header_and_unfinished_files() {
        let mut w = TrafficWriter::new(Vec::new()).unwrap();
        assert!(matches!(w.write(&query(1)), Err(TrafficError::MissingHeader)));

        let mut bytes = file(100, 10);
        bytes.truncate(bytes.len() - 3);
        assert!(matches!(TrafficReader::open(Cursor::new(bytes)), Err(TrafficError::Unfinished)));

        assert!(matches!(
            TrafficReader::open(Cursor::new(b"hello world, not a file".to_vec())),
            Err(TrafficError::BadMagic)
        ));
    }

    #[test]
    fn damaged_block_is_reported_not_panicked() {
        let mut bytes = file(2_000, 100);
        // Flip bytes in the middle of the data area.
        let mid = bytes.len() / 2;
        for b in &mut bytes[mid..mid + 32] {
            *b ^= 0xA5;
        }
        if let Ok(mut r) = TrafficReader::open(Cursor::new(bytes)) {
            let results: Vec<_> = r.records().collect();
            assert!(results.iter().any(|x| x.is_err()));
        }
    }

    #[test]
    fn compresses_well() {
        let bytes = file(100_000, 4096);
        let per_stmt = bytes.len() as f64 / 100_000.0;
        assert!(per_stmt < 40.0, "{per_stmt} bytes per statement");
    }
}
