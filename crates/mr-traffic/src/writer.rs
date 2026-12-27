use std::io::Write;

use crate::{MAGIC, Record, Result, TRAILER_MAGIC, TrafficError};

#[derive(Debug, Clone, Copy)]
pub struct WriterOptions {
    /// Records per block. Larger blocks compress better; smaller ones seek more precisely.
    pub block_records: usize,
    /// zstd level, 1–22.
    pub level: i32,
}

impl Default for WriterOptions {
    fn default() -> Self {
        WriterOptions { block_records: 4096, level: 3 }
    }
}

/// Writes a traffic file. The first record must be a [`Record::Header`]; call [`TrafficWriter::finish`] at the end,
/// or the file has no index and readers refuse it.
pub struct TrafficWriter<W: Write> {
    out: W,
    offset: u64,
    opts: WriterOptions,
    buf: Vec<u8>,
    in_block: usize,
    block_first_t: Option<u64>,
    last_t: u64,
    index: Vec<(u64, u64)>,
    records: u64,
}

impl<W: Write> TrafficWriter<W> {
    pub fn new(out: W) -> Result<Self> {
        Self::with_options(out, WriterOptions::default())
    }

    pub fn with_options(mut out: W, opts: WriterOptions) -> Result<Self> {
        out.write_all(MAGIC)?;
        Ok(TrafficWriter {
            out,
            offset: MAGIC.len() as u64,
            opts: WriterOptions { block_records: opts.block_records.max(1), level: opts.level.clamp(1, 22) },
            buf: Vec::with_capacity(1 << 20),
            in_block: 0,
            block_first_t: None,
            last_t: 0,
            index: Vec::new(),
            records: 0,
        })
    }

    /// Append one record.
    pub fn write(&mut self, record: &Record) -> Result<()> {
        match (self.records, record) {
            (0, Record::Header(_)) => {}
            (0, _) => return Err(TrafficError::MissingHeader),
            (_, Record::Header(_)) => return Err(TrafficError::Corrupt("a second Header record".into())),
            (_, Record::Index { .. }) => {
                return Err(TrafficError::Corrupt("Index records are written by finish()".into()));
            }
            _ => {}
        }
        if let Some(t) = record.t() {
            self.last_t = self.last_t.max(t);
            self.block_first_t.get_or_insert(t);
        }
        // Length prefix first as a placeholder, then the record encoded straight into the block buffer.
        let at = self.buf.len();
        self.buf.extend_from_slice(&[0u8; 4]);
        self.buf = postcard::to_extend(record, std::mem::take(&mut self.buf))?;
        let len = u32::try_from(self.buf.len() - at - 4)
            .map_err(|_| TrafficError::Corrupt("record larger than 4 GiB".into()))?;
        self.buf[at..at + 4].copy_from_slice(&len.to_le_bytes());
        self.in_block += 1;
        self.records += 1;
        if self.in_block >= self.opts.block_records {
            self.flush_block()?;
        }
        Ok(())
    }

    /// Records written so far, the header included.
    pub fn records_written(&self) -> u64 {
        self.records
    }

    fn flush_block(&mut self) -> Result<()> {
        if self.in_block == 0 {
            return Ok(());
        }
        // A block of untimed records (fingerprints, commits) is placed at the latest time seen so far.
        let t = self.block_first_t.take().unwrap_or(self.last_t);
        self.index.push((t, self.offset));
        let raw = std::mem::take(&mut self.buf);
        self.write_block(&raw)?;
        self.buf = raw;
        self.buf.clear();
        self.in_block = 0;
        Ok(())
    }

    fn write_block(&mut self, raw: &[u8]) -> Result<()> {
        let compressed = zstd::bulk::compress(raw, self.opts.level)?;
        let clen = u32::try_from(compressed.len()).map_err(|_| TrafficError::Corrupt("block too large".into()))?;
        let rlen = u32::try_from(raw.len()).map_err(|_| TrafficError::Corrupt("block too large".into()))?;
        self.out.write_all(&clen.to_le_bytes())?;
        self.out.write_all(&rlen.to_le_bytes())?;
        self.out.write_all(&compressed)?;
        self.offset += 8 + compressed.len() as u64;
        Ok(())
    }

    /// Flush the last block, write the index and the trailer, and return the inner writer.
    pub fn finish(mut self) -> Result<W> {
        if self.records == 0 {
            return Err(TrafficError::MissingHeader);
        }
        self.flush_block()?;
        let index_offset = self.offset;
        let index = Record::Index { offsets: std::mem::take(&mut self.index) };
        let bytes = postcard::to_allocvec(&index)?;
        let mut raw = Vec::with_capacity(bytes.len() + 4);
        raw.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        raw.extend_from_slice(&bytes);
        self.write_block(&raw)?;
        self.out.write_all(&index_offset.to_le_bytes())?;
        self.out.write_all(TRAILER_MAGIC)?;
        self.out.flush()?;
        Ok(self.out)
    }
}
