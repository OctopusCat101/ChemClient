use std::ffi::c_void;

pub mod convert;
pub mod resample;

unsafe extern "C" {
    fn chem_sbc_encoder_size() -> u32;
    fn chem_sbc_encoder_init(memory: *mut c_void, size: u32, bitpool: u8, mode: u8) -> *mut c_void;
    fn chem_sbc_encoder_encode(
        context: *mut c_void,
        pcm: *const i16,
        frames: u32,
        output: *mut u8,
        capacity: u32,
    ) -> i32;
    fn chem_sbc_decode_frame(context: *mut c_void, frame: *const u8, length: u32, pcm: *mut i16) -> i32;
}

pub struct Decoder {
    storage: Vec<u8>,
    offset: usize,
    header: [u8; 3],
    frame_bytes: usize,
}

impl Decoder {
    pub fn new(bitpool: u8, mode: u8) -> Result<Self, String> {
        let Encoder { _storage: storage, context, frame_bytes } = Encoder::new(bitpool, mode)?;
        // The C state and its private storage stay in the same allocation.
        let offset = context as usize - storage.as_ptr() as usize;
        Ok(Self { storage, offset, header: [0x9c, 0xb1 | mode << 2, bitpool], frame_bytes })
    }

    pub fn decode(&mut self, frame: &[u8], pcm: &mut [i16; 256]) -> Result<(), String> {
        if frame.len() != self.frame_bytes || !frame.starts_with(&self.header) {
            return Err("Invalid SBC frame".into());
        }
        let rc = unsafe {
            chem_sbc_decode_frame(
                self.storage.as_mut_ptr().add(self.offset).cast(),
                frame.as_ptr(),
                frame.len() as u32,
                pcm.as_mut_ptr(),
            )
        };
        if rc == 0 { Ok(()) } else { Err(format!("SBC decoding failed: {rc}")) }
    }
}

pub struct Encoder {
    // Moving the handle never moves the allocation referenced by the C state.
    _storage: Vec<u8>,
    context: *mut c_void,
    frame_bytes: usize,
}

impl Encoder {
    pub fn new(bitpool: u8, mode: u8) -> Result<Self, String> {
        if !(27..=53).contains(&bitpool) || !matches!(mode, 2 | 3) {
            return Err("Unsupported SBC profile".into());
        }
        let size = unsafe { chem_sbc_encoder_size() };
        let mut storage = vec![0; size as usize];
        let context =
            unsafe { chem_sbc_encoder_init(storage.as_mut_ptr().cast(), size, bitpool, mode) };
        if context.is_null() {
            return Err("SBC initialization failed".into());
        }
        Ok(Self {
            _storage: storage,
            context,
            frame_bytes: 12 + usize::from(mode == 3) + 2 * bitpool as usize,
        })
    }

    pub fn encode(&mut self, pcm: &[i16; 256], output: &mut [u8; 119]) -> Result<usize, String> {
        let result = unsafe {
            chem_sbc_encoder_encode(
                self.context,
                pcm.as_ptr(),
                128,
                output.as_mut_ptr(),
                output.len() as u32,
            )
        };
        if result != self.frame_bytes as i32 {
            return Err(format!("SBC encoding failed: {result}"));
        }
        Ok(result as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_profile_emits_expected_frame_header() {
        for mode in [2, 3] {
            for bitpool in [27, 39, 53] {
                let mut encoder = Encoder::new(bitpool, mode).unwrap();
                let mut frame = [0; 119];
                let n = encoder.encode(&[0; 256], &mut frame).unwrap();
                assert_eq!(n, 12 + usize::from(mode == 3) + 2 * bitpool as usize);
                assert_eq!(&frame[..3], &[0x9c, 0xb1 | mode << 2, bitpool]);
            }
        }
    }
}
