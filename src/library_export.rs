use crate::{
    astrobox::psys_host_v4::dialog, deadline, export_mp3::Transcoder, state, transfer, ui,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    cell::RefCell,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const CHUNK: usize = 4000;
thread_local! {
    static JOB: RefCell<Option<Job>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub struct View {
    pub id: u64,
    pub busy: bool,
    pub saving: bool,
    pub percent: Option<u64>,
    pub message: String,
}

struct Job {
    addr: String,
    epoch: u64,
    id: u64,
    track: Value,
    download: Option<Download>,
    last_render: Instant,
}

struct Staging(PathBuf);

impl Staging {
    fn open() -> Result<(Self, File), String> {
        #[cfg(not(test))]
        let directory = PathBuf::from("media");
        #[cfg(test)]
        let directory = std::env::temp_dir();
        fs::create_dir_all(&directory).map_err(local_error)?;
        let seq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = directory.join(format!(".library-export-{seq}.part"));
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(local_error)?;
        Ok((Self(path), file))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn local_error(error: impl std::fmt::Display) -> String {
    format!("无法保存歌曲：{error}")
}

#[derive(Deserialize)]
struct TrackFiles {
    id: u64,
    files: Vec<ExportFile>,
    #[serde(default)]
    recording_gain_applied: bool,
}

#[derive(Deserialize)]
struct ExportFile {
    kind: u8,
    extension: String,
    size: u32,
}

fn filename(id: u64, track: &Value) -> String {
    let name: String = track["name"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(64)
        .map(|c| {
            if c.is_control() || "/\\:<>?\"|*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim_matches([' ', '.']);
    format!(
        "{id} {}.mp3",
        if name.is_empty() { "NoirMusic" } else { name }
    )
}

fn chunk(body: &[u8], offset: u32, file_size: u32) -> Result<&[u8], String> {
    let invalid = || "歌曲分块校验失败".to_owned();
    let expected = file_size
        .checked_sub(offset)
        .ok_or_else(invalid)?
        .min(CHUNK as u32);
    if expected == 0
        || body.len() != 12 + expected as usize
        || &body[..4] != b"NMX1"
        || body[4..8] != offset.to_le_bytes()
        || body[8..12] != (!transfer::crc32(!0, &body[12..])).to_le_bytes()
    {
        return Err(invalid());
    }
    Ok(&body[12..])
}

struct Download {
    file: File,
    scratch: Staging,
    transcoder: Option<Transcoder>,
    size: u32,
    offset: u32,
}

fn is_recording(id: u64, track: &Value) -> bool {
    // Legacy recordings have a timestamp-based ID and a recorder-owned artist.
    const FIRST_ID: u64 = 1 << 52;
    const LAST_ID: u64 = FIRST_ID + u32::MAX as u64 * 100 + 99;
    (FIRST_ID..=LAST_ID).contains(&id)
        && track["artists"].as_array().is_some_and(|artists| {
            artists.len() == 1 && artists[0]["id"] == 0 && artists[0]["name"] == "录音"
        })
}

impl Download {
    fn open(selected: TrackFiles, id: u64, track: &Value) -> Result<Self, String> {
        if selected.id != id || selected.files.len() > 4 {
            return Err("曲目文件列表无效".into());
        }
        let mut audio = selected.files.iter().filter(|file| file.kind == 0);
        let source = audio.next().ok_or("曲目没有音频文件")?;
        if audio.next().is_some() || !(1..=128 * 1024 * 1024).contains(&source.size) {
            return Err("曲目文件信息无效".into());
        }
        let transcoder = match source.extension.as_str() {
            "mp3" => None,
            "nsbc" => Some(Transcoder::new(
                source.size,
                !selected.recording_gain_applied && is_recording(id, track),
            )),
            _ => return Err("曲目音频格式不支持导出".into()),
        };
        let (scratch, file) = Staging::open()?;
        Ok(Self {
            file,
            scratch,
            transcoder,
            size: source.size,
            offset: 0,
        })
    }

    fn request(&self, id: u64) -> Option<Vec<u8>> {
        if self.offset == self.size {
            return None;
        }
        let mut args = id.to_le_bytes().to_vec();
        args.push(0);
        args.extend(self.offset.to_le_bytes());
        Some(args)
    }

    fn write(&mut self, body: &[u8]) -> Result<(), String> {
        let data = chunk(body, self.offset, self.size)?;
        if let Some(transcoder) = &mut self.transcoder {
            transcoder.write(data, &mut self.file)?;
        } else {
            self.file.write_all(data).map_err(local_error)?;
        }
        self.offset += data.len() as u32;
        Ok(())
    }

    fn finish(mut self) -> Result<(File, Staging), String> {
        if self.offset != self.size {
            return Err("歌曲下载不完整".into());
        }
        if let Some(transcoder) = self.transcoder.take() {
            transcoder.finish(&mut self.file)?;
        }
        self.file.seek(SeekFrom::Start(0)).map_err(local_error)?;
        Ok((self.file, self.scratch))
    }
}

pub async fn start(id: u64) -> Result<(), String> {
    let s = state::snapshot();
    if !s.library_export_supported {
        return Err("请先更新手环上的 NoirMusic".into());
    }
    if !s.music_connected() || s.active || s.transcoding || s.installing || transfer::busy() {
        return Err("请等待连接就绪及当前操作结束".into());
    }
    let track = s
        .library
        .into_iter()
        .find(|track| track["id"].as_u64() == Some(id) && track["native"] == true)
        .ok_or("曲目已不在列表，请刷新曲库")?;
    JOB.set(Some(Job {
        addr: s.addr,
        epoch: s.connection_epoch,
        id,
        track,
        download: None,
        last_render: Instant::now(),
    }));
    state::with(|s| {
        s.active = true;
        s.library_export = Some(View {
            id,
            busy: true,
            saving: false,
            percent: None,
            message: "正在读取歌曲…".into(),
        });
    });
    ui::rerender();
    // Return after dispatch. Host transport and timer events advance the job.
    if let Err(error) = transfer::send_command(8, id.to_le_bytes().to_vec()).await {
        failed(error);
    }
    Ok(())
}

fn complete(id: u64, message: String) {
    state::with(|s| {
        if let Some(view) = s.library_export.as_mut().filter(|view| view.id == id) {
            view.busy = false;
            view.saving = false;
            view.percent = None;
            view.message = message;
            s.active = false;
        }
    });
    ui::rerender();
}

pub fn failed(message: String) {
    let job = JOB.take();
    if let Some(job) = job {
        transfer::clear_export_request();
        let id = job.id;
        drop(job);
        complete(id, message);
    }
}

pub fn cancel(id: u64) {
    let current = JOB.with_borrow(|slot| slot.as_ref().map(|job| job.id));
    if current == Some(id) {
        failed("已取消导出".into());
    }
}

pub fn disconnected() {
    failed("手环已断开，导出未完成".into());
}

pub async fn received(op: u8, result: Result<Vec<u8>, String>) {
    let mut render = false;
    let next = JOB.with_borrow_mut(|slot| {
        let Some(job) = slot.as_mut() else {
            return Ok(None);
        };
        if !state::with(|s| {
            s.connection_epoch == job.epoch && s.addr == job.addr && s.music_connected()
        }) {
            return Err("手环连接已变化，导出未完成".into());
        }
        let body = result?;
        match (op, job.download.as_mut()) {
            (8, None) => {
                let selected = serde_json::from_slice(&body).map_err(|_| "曲目文件信息无效")?;
                job.download = Some(Download::open(selected, job.id, &job.track)?);
            }
            (9, Some(download)) => download.write(&body)?,
            _ => return Err("导出应答顺序无效".into()),
        }
        let download = job.download.as_ref().unwrap();
        let args = download.request(job.id);
        if args.is_none() || op == 8 || job.last_render.elapsed().as_millis() >= 400 {
            job.last_render = Instant::now();
            render = true;
            state::with(|s| {
                if let Some(view) = s.library_export.as_mut() {
                    view.percent =
                        Some(u64::from(download.offset) * 100 / u64::from(download.size));
                    view.saving = args.is_none();
                    view.message = if view.saving {
                        "正在保存…"
                    } else {
                        "正在导出…"
                    }
                    .into();
                }
            });
        }
        Ok(args)
    });
    if render {
        ui::rerender();
    }
    match next {
        Ok(Some(args)) => {
            if let Err(error) = transfer::send_command(9, args).await {
                failed(error);
            }
        }
        // Leave the transport callback before opening the save dialog.
        Ok(None) => (),
        Err(error) => failed(error),
    }
}

pub async fn save_ready() {
    let job = JOB.with_borrow_mut(|slot| {
        if slot
            .as_ref()
            .and_then(|job| job.download.as_ref())
            .is_some_and(|download| download.offset == download.size)
        {
            slot.take()
        } else {
            None
        }
    });
    let Some(job) = job else { return };
    let id = job.id;
    let result = async {
        let name = filename(id, &job.track);
        let (mut file, scratch) = job.download.unwrap().finish()?;
        let saved = save(&mut file, name).await;
        drop(file);
        drop(scratch);
        saved
    }
    .await;
    complete(id, result.err().unwrap_or_else(|| "已导出".into()));
}

async fn save(file: &mut File, name: String) -> Result<(), String> {
    let session = dialog::save_file_start(dialog::FilterConfig {
        multiple: false,
        extensions: vec!["mp3".into()],
        default_directory: String::new(),
        default_file_name: name,
    })
    .await
    .map_err(local_error)?;
    let id = session.session_id;
    let result = async {
        if session.name.is_empty() {
            return Err("已取消导出".into());
        }
        let mut block = vec![0u8; 64 * 1024];
        loop {
            let n = file.read(&mut block).map_err(local_error)?;
            if n == 0 {
                break;
            }
            deadline::bounded(
                30_000,
                dialog::save_file_write_chunk(id, block[..n].to_vec()),
            )
            .await
            .map_err(|_| "本地写入超时")?
            .map_err(local_error)?;
        }
        deadline::bounded(30_000, dialog::save_file_finish(id))
            .await
            .map_err(|_| "本地保存超时")?
            .map_err(local_error)
    }
    .await;
    if result.is_err() {
        let _ = deadline::bounded(5_000, dialog::save_file_abort(id)).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use noirmusic_format::{Header, Profile};
    use serde_json::json;

    fn packet(offset: u32, data: &[u8]) -> Vec<u8> {
        let mut bytes = b"NMX1".to_vec();
        bytes.extend(offset.to_le_bytes());
        bytes.extend((!transfer::crc32(!0, data)).to_le_bytes());
        bytes.extend(data);
        bytes
    }

    #[test]
    fn chunks_reject_corruption_truncation_and_wrong_offsets() {
        let mut bytes = packet(4000, b"abc");
        assert_eq!(chunk(&bytes, 4000, 4003).unwrap(), b"abc");
        assert!(chunk(&bytes, 4001, 4004).is_err());
        assert!(chunk(&bytes[..14], 4000, 4003).is_err());
        bytes[14] = 0;
        assert!(chunk(&bytes, 4000, 4003).is_err());
    }

    #[test]
    fn selected_recording_exports_decodable_mp3() {
        let id = (1u64 << 52) + 170_000_000_000;
        let track = json!({ "id": id, "name": "../录音", "artists": [{"id": 0, "name": "录音"}] });
        assert_eq!(filename(id, &track), format!("{id} _录音.mp3"));
        let header = Header {
            profile: Profile::DEFAULT,
            samples: 11_427,
        };
        let p = header.profile;
        let mut sbc = noirmusic_sbc_codec::Encoder::new(p.bitpool, p.mode).unwrap();
        let mut source = header.encode().to_vec();
        for i in 0..header.frames() {
            let pcm = std::array::from_fn(|n| {
                let phase =
                    ((i as usize * 128 + n / 2) % 100) as f32 * std::f32::consts::TAU / 100.0;
                (phase.sin() * 500.0) as i16
            });
            let mut frame = [0; 119];
            let n = sbc.encode(&pcm, &mut frame).unwrap();
            source.extend_from_slice(&frame[..n]);
        }
        let export = |metadata: &Value, gain_applied: Option<bool>| {
            let mut selected = json!({
                "id": id, "files": [
                    { "kind": 0, "extension": "nsbc", "size": source.len() },
                    { "kind": 2, "extension": "lrc", "size": 3 }
                ]
            });
            if let Some(gain_applied) = gain_applied {
                selected["recording_gain_applied"] = gain_applied.into();
            }
            let selected = serde_json::from_value(selected).unwrap();
            let mut download = Download::open(selected, id, metadata).unwrap();
            for (index, data) in source.chunks(CHUNK).enumerate() {
                let offset = (index * CHUNK) as u32;
                let args = download.request(id).unwrap();
                assert_eq!(&args[..8], &id.to_le_bytes());
                assert_eq!(args[8], 0);
                assert_eq!(&args[9..], &offset.to_le_bytes());
                download.write(&packet(offset, data)).unwrap();
            }
            assert!(download.request(id).is_none());
            let (mut file, scratch) = download.finish().unwrap();
            let mut mp3 = Vec::new();
            file.read_to_end(&mut mp3).unwrap();
            drop(file);
            drop(scratch);
            mp3
        };
        let mp3 = export(&track, None);
        let already_louder = export(&track, Some(true));
        assert_eq!(already_louder, export(&json!({}), Some(false)));
        let measure = |mp3: &[u8]| {
            let mut decoder = nanomp3::Decoder::new();
            let mut pcm = [0; nanomp3::MAX_SAMPLES_PER_FRAME];
            let mut remaining = mp3;
            let mut decoded_frames = 0;
            let mut energy = 0u64;
            while !remaining.is_empty() {
                let (used, info) = decoder.decode(remaining, &mut pcm);
                if used == 0 {
                    break;
                }
                remaining = &remaining[used..];
                if let Some(info) = info {
                    assert_eq!(info.sample_rate, 44_100);
                    assert_eq!(info.channels.num(), 2);
                    decoded_frames += 1;
                    energy += pcm[..info.samples_produced * 2]
                        .iter()
                        .map(|&sample| u64::from(sample.unsigned_abs()).pow(2))
                        .sum::<u64>();
                }
            }
            assert!(decoded_frames >= 8 && energy > 0);
            energy
        };
        assert!(measure(&mp3) >= 32 * measure(&already_louder));
    }

    #[test]
    fn original_mp3_bytes_are_unchanged() {
        let source = b"ID3 original MP3 bytes";
        let selected = serde_json::from_value(json!({
            "id": 7, "files": [{ "kind": 0, "extension": "mp3", "size": source.len() }]
        }))
        .unwrap();
        let mut download = Download::open(selected, 7, &Value::Null).unwrap();
        download.write(&packet(0, source)).unwrap();
        let (mut file, scratch) = download.finish().unwrap();
        let mut mp3 = Vec::new();
        file.read_to_end(&mut mp3).unwrap();
        assert_eq!(mp3, source);
        drop(file);
        drop(scratch);
    }
}
