//! The Xbox's ADPCM: IMA's algorithm in blocks of 64 samples, 36 bytes for each channel.

/// Samples of a block that are played.
pub const SAMPLES: usize = 64;
/// Bytes of a block for one channel.
pub const BLOCK: usize = 36;

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157,
    173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707,
    1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899,
    15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const INDEX_STEPS: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

/// Decodes one channel of a block with `channels` of them: a header with the
/// first sample and the step, then four bytes for each channel in turn. The
/// block's 65th sample is left out. A block with a bad header is silent.
pub fn decode(block: &[u8], channel: usize, channels: usize) -> [i16; SAMPLES] {
    let mut samples = [0; SAMPLES];
    let header = &block[4 * channel..][..4];
    let mut value = i16::from_le_bytes([header[0], header[1]]) as i32;
    let mut index = header[2] as i32;
    if index >= STEPS.len() as i32 || header[3] != 0 {
        return samples;
    }
    samples[0] = value as i16;
    let words = block[4 * channels..].as_chunks::<4>().0.iter().skip(channel).step_by(channels);
    let codes = words.flatten().flat_map(|byte| [byte & 15, byte >> 4]);
    for (sample, code) in samples[1..].iter_mut().zip(codes) {
        let step = STEPS[index as usize];
        let parts = [step >> 2, step >> 1, step];
        let delta = (0..3).filter(|bit| code >> bit & 1 != 0).fold(step >> 3, |delta, bit| delta + parts[bit]);
        value = (value + if code & 8 != 0 { -delta } else { delta }).clamp(i16::MIN as i32, i16::MAX as i32);
        index = (index + INDEX_STEPS[code as usize & 7]).clamp(0, STEPS.len() as i32 - 1);
        *sample = value as i16;
    }
    samples
}
