//! A directory in place of Telegram, for tests: `ROOST_TG_FAKE=<directory>`.
//!
//! Two files change how it behaves: `chunk` holds the largest piece in bytes, and
//! `fail-at` the message number whose upload breaks off.
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{Piece, Sink, Stored};

pub struct Fake(PathBuf);

impl Fake {
    pub fn open(dir: PathBuf) -> Self {
        Self(dir)
    }

    pub fn knob(&self, name: &str) -> Option<u64> {
        let text = fs::read_to_string(self.0.join(name)).ok()?;
        text.trim().parse().ok()
    }

    fn data(&self, id: i32) -> PathBuf {
        self.0.join(format!("{id}.data"))
    }
    fn note(&self, id: i32) -> PathBuf {
        self.0.join(format!("{id}.json"))
    }

    pub fn put(&self, piece: &Piece<'_>) -> Result<i32> {
        // Numbers are never reused, as in a real channel.
        let id = self.knob("last").unwrap_or(0) as i32 + 1;
        fs::write(self.0.join("last"), id.to_string())?;
        if self.knob("fail-at") == Some(id as u64) {
            bail!("测试：上传中断");
        }
        let mut from = fs::File::open(piece.file)?;
        from.seek(SeekFrom::Start(piece.offset))?;
        let copied = std::io::copy(
            &mut from.take(piece.size),
            &mut fs::File::create(self.data(id))?,
        )?;
        anyhow::ensure!(copied == piece.size, "文件变短了");
        let note = json!({"name":piece.name,"caption":piece.caption});
        fs::write(self.note(id), note.to_string())?;
        Ok(id)
    }

    pub fn look(&self, ids: &[i32]) -> Result<Vec<Option<Stored>>> {
        let one = |id: &i32| {
            let size = fs::metadata(self.data(*id)).ok()?.len();
            let note: Value = serde_json::from_slice(&fs::read(self.note(*id)).ok()?).ok()?;
            let name = note["name"].as_str()?.into();
            Some(Stored { name, size })
        };
        Ok(ids.iter().map(one).collect())
    }

    pub fn take(&self, id: i32, sink: Sink<'_>) -> Result<()> {
        let mut file = fs::File::open(self.data(id)).context("没有这条消息")?;
        let mut buffer = vec![0; 1 << 19];
        loop {
            match file.read(&mut buffer)? {
                0 => return Ok(()),
                n => sink(&buffer[..n])?,
            }
        }
    }

    pub fn discard(&self, ids: &[i32]) -> Result<()> {
        for id in ids {
            fs::remove_file(self.data(*id))?;
            fs::remove_file(self.note(*id))?;
        }
        Ok(())
    }
}
