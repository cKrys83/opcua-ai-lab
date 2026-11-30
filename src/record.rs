//! The recorded notification stream. One JSON object per line.
//!
//! A recording holds exactly what the subscription delivered, in delivery order, so the
//! cache can be rebuilt offline and an engine can be asked the same thing again.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Val {
    Bool(bool),
    Num(f64),
    Text(String),
    Null,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Item {
    pub node: String,
    pub value: Val,
    /// Raw OPC UA StatusCode.
    pub status: u32,
    pub source_ts_us: Option<i64>,
    pub server_ts_us: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Batch {
    /// Sequence number of the NotificationMessage.
    pub seq: u32,
    /// PublishTime set by the server.
    pub publish_time_us: i64,
    /// Client wall clock at reception.
    pub recv_wall_us: i64,
    /// Client monotonic clock at reception, relative to the start of the run.
    pub recv_mono_us: u64,
    /// Empty for a keep-alive.
    pub items: Vec<Item>,
    /// Which subscription delivered it: 0 for the main (or only) one, 1 for the fast one.
    #[serde(default)]
    pub sub: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Header {
    pub endpoint: String,
    pub requested_publishing_ms: f64,
    pub revised_publishing_ms: f64,
    pub sampling_ms: f64,
    pub queue_size: u32,
    pub monitored_items: usize,
    /// Set when a second, faster subscription carries the alarms and discrete states.
    #[serde(default)]
    pub fast_requested_ms: Option<f64>,
    #[serde(default)]
    pub fast_revised_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    Header(Header),
    Batch(Batch),
}

pub struct Writer {
    out: BufWriter<File>,
}

impl Writer {
    pub fn create(path: &Path) -> anyhow::Result<Writer> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        Ok(Writer { out: BufWriter::new(File::create(path)?) })
    }

    pub fn write<T: Serialize>(&mut self, line: &T) -> anyhow::Result<()> {
        serde_json::to_writer(&mut self.out, line)?;
        self.out.write_all(b"\n")?;
        // A run can be killed at any time; keep the file usable.
        self.out.flush()?;
        Ok(())
    }
}

pub fn read(path: &Path) -> anyhow::Result<(Option<Header>, Vec<Batch>)> {
    let mut header = None;
    let mut batches = Vec::new();
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Record>(&line)? {
            Record::Header(h) => header = Some(h),
            Record::Batch(b) => batches.push(b),
        }
    }
    Ok((header, batches))
}
