//! Bounded gain for microphone PCM, before lossy encoding.

pub fn amplify_voice(sample: i16) -> i16 {
    const KNEE: u32 = 14_000;
    const HEADROOM: u32 = 14_000;
    let boosted = u32::from(sample.unsigned_abs()) * 8;
    let level = if boosted <= KNEE {
        boosted
    } else {
        let excess = boosted - KNEE;
        KNEE + HEADROOM * excess / (HEADROOM + excess)
    } as i16;
    if sample < 0 { -level } else { level }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_samples_gain_eighteen_db_without_clipping_peaks() {
        assert_eq!(amplify_voice(0), 0);
        assert_eq!(amplify_voice(100), 800);
        assert_eq!(amplify_voice(-100), -800);
        assert!(amplify_voice(2_000) < 16_000);
        assert!(amplify_voice(i16::MAX) < 28_000);
        assert!(amplify_voice(i16::MIN) > -28_000);
    }
}
