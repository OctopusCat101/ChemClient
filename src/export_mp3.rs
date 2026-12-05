use noirmusic_format::{
    FRAME_SAMPLES, HEADER_SIZE, Header, SAMPLE_RATE, recording_level::amplify_voice,
};
use noirmusic_sbc_codec::Decoder;
use shine_rs::{Mp3Encoder, Mp3EncoderConfig, StereoMode};
use std::io::Write;

pub struct Transcoder {
    source_size: u32,
    boost_recording: bool,
    pending: Vec<u8>,
    codec: Option<Codec>,
}

struct Codec {
    decoder: Decoder,
    encoder: Mp3Encoder,
    frame_bytes: usize,
    remaining: u64,
}

impl Transcoder {
    pub fn new(source_size: u32, boost_recording: bool) -> Self {
        Self {
            source_size,
            boost_recording,
            pending: Vec::new(),
            codec: None,
        }
    }

    pub fn write(&mut self, bytes: &[u8], output: &mut impl Write) -> Result<(), String> {
        self.pending.extend_from_slice(bytes);
        let mut consumed = 0;
        if self.codec.is_none() {
            if self.pending.len() < HEADER_SIZE {
                return Ok(());
            }
            let header = Header::parse(&self.pending)
                .filter(|header| header.file_bytes() == u64::from(self.source_size))
                .ok_or("录音或 SBC 音频文件不完整")?;
            let p = header.profile;
            self.codec = Some(Codec {
                decoder: Decoder::new(p.bitpool, p.mode)
                    .map_err(|e| format!("SBC 解码器初始化失败：{e}"))?,
                encoder: Mp3Encoder::new(
                    Mp3EncoderConfig::new()
                        .sample_rate(SAMPLE_RATE)
                        .bitrate(128)
                        .channels(2)
                        .stereo_mode(StereoMode::Stereo),
                )
                .map_err(|e| format!("MP3 编码器初始化失败：{e}"))?,
                frame_bytes: p.frame_bytes(),
                remaining: header.samples,
            });
            consumed = HEADER_SIZE;
        }
        let codec = self.codec.as_mut().unwrap();
        let mut frame = [0i16; FRAME_SAMPLES as usize * 2];
        let mut pcm =
            Vec::with_capacity((self.pending.len() - consumed) / codec.frame_bytes * frame.len());
        for bytes in self.pending[consumed..].chunks_exact(codec.frame_bytes) {
            if codec.remaining == 0 {
                return Err("SBC 音频多出无效帧".into());
            }
            codec
                .decoder
                .decode(bytes, &mut frame)
                .map_err(|e| format!("无法解码 SBC 音频：{e}"))?;
            let frames = codec.remaining.min(FRAME_SAMPLES.into());
            let valid = &frame[..frames as usize * 2];
            if self.boost_recording {
                pcm.extend(valid.iter().copied().map(amplify_voice));
            } else {
                pcm.extend_from_slice(valid);
            }
            codec.remaining -= frames;
            consumed += codec.frame_bytes;
        }
        self.pending.drain(..consumed);
        if !pcm.is_empty() {
            for bytes in codec
                .encoder
                .encode_interleaved(&pcm)
                .map_err(|e| format!("无法转换为 MP3：{e}"))?
            {
                output.write_all(&bytes).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    pub fn finish(self, output: &mut impl Write) -> Result<(), String> {
        let mut codec = self
            .codec
            .filter(|codec| codec.remaining == 0 && self.pending.is_empty())
            .ok_or("录音或 SBC 音频文件不完整")?;
        let tail = codec
            .encoder
            .finish()
            .map_err(|e| format!("无法完成 MP3 编码：{e}"))?;
        output.write_all(&tail).map_err(|e| e.to_string())
    }
}
