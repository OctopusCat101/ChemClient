use crate::{astrobox::psys_host_v4::dialog, deadline, state, transfer, ui};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use zip::{ZipWriter, write::SimpleFileOptions};

const CHUNK: usize = 4000;
const MAX_TRACKS: usize = 4096;
static CANCEL: AtomicBool = AtomicBool::new(false);

struct Export {
    epoch: u64,
    addr: String,
}

impl Export {
    fn check(&self) -> Result<(), String> {
        if CANCEL.load(Ordering::Acquire) {
            return Err("已取消导出".into());
        }
        if !state::with(|s| {
            s.connection_epoch == self.epoch && s.addr == self.addr && s.music_connected()
        }) {
            return Err("手环连接已变化，导出未完成".into());
        }
        Ok(())
    }

    async fn read(&self, op: u8, args: Vec<u8>) -> Result<Vec<u8>, String> {
        self.check()?;
        let reply = transfer::export_request(op, args).await?;
        self.check()?;
        Ok(reply)
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        state::with(|s| {
            s.library_export = None;
            s.active = false;
        });
    }
}

pub fn cancel() {
    CANCEL.store(true, Ordering::Release);
    transfer::cancel_export("已取消导出");
}

struct Staging(PathBuf);

impl Staging {
    fn open() -> Result<(Self, File), String> {
        fs::create_dir_all("media").map_err(local_error)?;
        let seq = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let path = PathBuf::from(format!("media/.library-export-{seq}.part"));
        let file = OpenOptions::new().create_new(true).read(true).write(true)
            .open(&path).map_err(local_error)?;
        Ok((Self(path), file))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn local_error(error: impl std::fmt::Display) -> String {
    format!("无法保存曲库：{error}")
}

#[derive(Deserialize)]
struct TrackFiles {
    id: u64,
    files: Vec<ExportFile>,
}

#[derive(Deserialize)]
struct ExportFile {
    kind: u8,
    extension: String,
    size: u32,
}

impl ExportFile {
    fn entry(&self, id: u64, name: &str) -> Option<(String, &'static str)> {
        let (label, extensions, limit) = match self.kind {
            0 => ("audio", &["mp3", "nsbc"][..], 128 * 1024 * 1024),
            1 => ("cover", &["ncv", "jpg", "jpeg", "png", "bin"][..], 1024 * 1024),
            2 => ("lyrics", &["lrc", "json", "txt"][..], 96 * 1024),
            3 => ("background", &["bin"][..], 1024 * 1024),
            _ => return None,
        };
        if !(1..=limit).contains(&self.size) || !extensions.contains(&self.extension.as_str()) {
            return None;
        }
        let name: String = name.chars().take(64)
            .map(|c| if c.is_control() || "/\\:<>?\"|*".contains(c) { '_' } else { c })
            .collect();
        let name = name.trim_matches([' ', '.']);
        Some((format!("tracks/{id} {}/{label}.{}", if name.is_empty() { "track" } else { name }, self.extension), label))
    }
}

fn chunk(body: &[u8], offset: u32, file_size: u32) -> Result<&[u8], String> {
    let invalid = || "曲库分块校验失败".to_owned();
    let expected = file_size.checked_sub(offset).ok_or_else(invalid)?.min(CHUNK as u32);
    if expected == 0 || body.len() != 12 + expected as usize
        || &body[..4] != b"NMX1"
        || body[4..8] != offset.to_le_bytes()
        || body[8..12] != (!transfer::crc32(!0, &body[12..])).to_le_bytes()
    {
        return Err(invalid());
    }
    Ok(&body[12..])
}

async fn tracks(export: &Export) -> Result<Vec<Value>, String> {
    let mut tracks = Vec::new();
    let mut expected = None;
    let mut ids = HashSet::new();
    loop {
        let index = tracks.len();
        let raw = export.read(2, (index as u32).to_le_bytes().to_vec()).await?;
        let page: Value = serde_json::from_slice(&raw).map_err(|_| "曲库列表无效")?;
        let total = page["total"].as_u64().filter(|n| *n <= MAX_TRACKS as u64)
            .ok_or("曲库数量无效")? as usize;
        let rows = page["tracks"].as_array().ok_or("曲库列表无效")?;
        if *expected.get_or_insert(total) != total || page["offset"].as_u64() != Some(index as u64)
            || rows.len() > 2 || index + rows.len() > total || (rows.is_empty() && index < total)
        {
            return Err("曲库已变化，请重新导出".into());
        }
        for row in rows {
            if row["native"] != true || !ids.insert(row["id"].as_u64().ok_or("曲目编号无效")?) {
                return Err("曲目列表无效".into());
            }
            tracks.push(row.clone());
        }
        if tracks.len() == total {
            return Ok(tracks);
        }
    }
}

async fn archive(export: &Export, file: File, mut tracks: Vec<Value>) -> Result<File, String> {
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let total = tracks.len();
    let mut last_render = Instant::now();
    let mut bytes = 0u64;
    for (index, track) in tracks.iter_mut().enumerate() {
        let id = track["id"].as_u64().ok_or("曲目编号无效")?;
        let name = track["name"].as_str().unwrap_or_default();
        let raw = export.read(8, id.to_le_bytes().to_vec()).await?;
        let selected: TrackFiles = serde_json::from_slice(&raw).map_err(|_| "曲目文件信息无效")?;
        if selected.id != id || selected.files.len() > 4
            || selected.files.first().is_none_or(|file| file.kind != 0)
        {
            return Err("曲目文件列表无效".into());
        }
        let mut paths = json!({});
        for file in selected.files {
            let (entry, label) = file.entry(id, name).ok_or("曲目文件信息无效")?;
            if !paths[label].is_null() {
                return Err("曲目文件重复".into());
            }
            bytes += u64::from(file.size);
            if bytes > 4_000_000_000 {
                return Err("曲库超过单个 ZIP 支持的大小".into());
            }
            zip.start_file(&entry, opts).map_err(local_error)?;
            paths[label] = entry.into();
            let mut offset = 0u32;
            while offset < file.size {
                let mut args = id.to_le_bytes().to_vec();
                args.push(file.kind);
                args.extend(offset.to_le_bytes());
                let raw = export.read(9, args).await?;
                let data = chunk(&raw, offset, file.size)?;
                zip.write_all(data).map_err(local_error)?;
                offset += data.len() as u32;
            }
        }
        track["files"] = paths;
        state::with(|s| s.library_export = Some((index + 1, total)));
        if index + 1 == total || last_render.elapsed().as_millis() >= 400 {
            ui::rerender();
            last_render = Instant::now();
        }
    }
    zip.start_file("library.json", opts).map_err(local_error)?;
    serde_json::to_writer(&mut zip, &json!({ "version": 1, "tracks": tracks }))
        .map_err(local_error)?;
    zip.finish().map_err(local_error)
}

pub async fn start() -> Result<(), String> {
    let s = state::snapshot();
    if !s.library_export_supported {
        return Err("请先更新手环上的 NoirMusic".into());
    }
    if !s.music_connected() || s.active || s.transcoding || s.installing || transfer::busy() {
        return Err("请等待连接就绪及当前操作结束".into());
    }
    CANCEL.store(false, Ordering::Release);
    let export = Export { epoch: s.connection_epoch, addr: s.addr };
    state::with(|s| {
        s.active = true;
        s.library_export = Some((0, 0));
        s.notice(state::NoticeOwner::Library, "正在读取曲库…");
    });
    ui::rerender();
    let tracks = tracks(&export).await?;
    if tracks.is_empty() {
        return Err("曲库为空".into());
    }
    state::with(|s| {
        s.library_export = Some((0, tracks.len()));
        s.notice(state::NoticeOwner::Library, "");
    });
    ui::rerender();
    let (_scratch, file) = Staging::open()?;
    let mut file = archive(&export, file, tracks).await?;
    file.seek(SeekFrom::Start(0)).map_err(local_error)?;
    state::with(|s| s.notice(state::NoticeOwner::Library, "请选择保存位置"));
    ui::rerender();
    let session = dialog::save_file_start(dialog::FilterConfig {
        multiple: false,
        extensions: vec!["zip".into()],
        default_directory: String::new(),
        default_file_name: "NoirMusic-Library.zip".into(),
    }).await.map_err(local_error)?;
    if session.name.is_empty() {
        dialog::save_file_abort(session.session_id).await;
        return Err("已取消导出".into());
    }
    let id = session.session_id;
    let saved = async {
        export.check()?;
        let mut block = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut block).map_err(local_error)?;
            if n == 0 { break; }
            deadline::bounded(30_000, dialog::save_file_write_chunk(id, block[..n].to_vec()))
                .await.map_err(|_| "本地写入超时")?.map_err(local_error)?;
            export.check()?;
        }
        deadline::bounded(30_000, dialog::save_file_finish(id))
            .await.map_err(|_| "本地保存超时")?.map_err(local_error)
    }.await;
    if let Err(error) = saved {
        let _ = deadline::bounded(5_000, dialog::save_file_abort(id)).await;
        return Err(error);
    }
    state::with(|s| s.notice(state::NoticeOwner::Library, "曲库已导出"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_reject_corruption_truncation_and_wrong_offsets() {
        let mut bytes = b"NMX1".to_vec();
        bytes.extend(4000u32.to_le_bytes());
        bytes.extend((!transfer::crc32(!0, b"abc")).to_le_bytes());
        bytes.extend(b"abc");
        assert_eq!(chunk(&bytes, 4000, 4003).unwrap(), b"abc");
        assert!(chunk(&bytes, 4001, 4004).is_err());
        assert!(chunk(&bytes[..14], 4000, 4003).is_err());
        bytes[14] = 0;
        assert!(chunk(&bytes, 4000, 4003).is_err());
    }

    #[test]
    fn recordings_keep_nsbc_and_zip_paths_cannot_escape_the_library() {
        let mut file = ExportFile { kind: 0, extension: "nsbc".into(), size: 4096 };
        assert_eq!(
            file.entry(7, "../录音").unwrap(),
            ("tracks/7 _录音/audio.nsbc".into(), "audio")
        );
        file.extension = "../exe".into();
        assert!(file.entry(7, "录音").is_none());
    }
}
