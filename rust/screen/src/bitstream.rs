//! H.264 as AirPlay sends it (units with their length in front, the parameter sets in an avcC) made into what
//! a decoder takes: units after start codes. Everything here comes from the network.

const START_CODE: [u8; 4] = [0, 0, 0, 1];
/// Real ones have less than 100 bytes.
const MAX_PARAMETERS: usize = 16 * 1024;

/// The parameter sets of an avcC with start codes. None: it can't be used.
pub fn parameters(avcc: &[u8]) -> Option<Vec<u8>> {
    if avcc.len() > MAX_PARAMETERS || avcc.first() != Some(&1) {
        return None;
    }
    let mut out = Vec::with_capacity(avcc.len() + 16);
    let mut rest = avcc.get(5..)?;
    // the SPS, then the PPS
    for (mask, kind) in [(0x1F, 7), (0xFF, 8)] {
        let (count, mut after) = rest.split_first()?;
        let mut found = false;
        for _ in 0..count & mask {
            let (length, data) = after.split_first_chunk::<2>()?;
            let (unit, next) = data.split_at_checked(usize::from(u16::from_be_bytes(*length)))?;
            if unit.first()? & 0x1F == kind {
                out.extend(START_CODE);
                out.extend(unit);
                found = true;
            }
            after = next;
        }
        if !found {
            return None;
        }
        rest = after;
    }
    Some(out)
}

/// Puts start codes in the place of the lengths. False: they don't fit the data.
pub fn to_start_codes(frame: &mut [u8]) -> bool {
    let mut rest = frame;
    while !rest.is_empty() {
        let Some((length, data)) = rest.split_first_chunk_mut::<4>() else { return false };
        let size = u32::from_be_bytes(*length) as usize;
        *length = START_CODE;
        if size == 0 {
            return false;
        }
        let Some((_, next)) = data.split_at_mut_checked(size) else { return false };
        rest = next;
    }
    true
}

/// Whether a decoder can begin with this frame (with start codes): it has a unit of the type 5.
pub fn is_key_frame(frame: &[u8]) -> bool {
    // (the first units are short: the slices are the last ones)
    frame.windows(5).take(4096).any(|part| part[..4] == START_CODE && part[4] & 0x1F == 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVCC: &[u8] = &[1, 100, 0, 40, 0xFF, 0xE1, 0, 3, 0x67, 1, 2, 1, 0, 2, 0x68, 9];

    #[test]
    fn makes_start_codes() {
        assert_eq!(parameters(AVCC).unwrap(), [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 9]);
        let mut frame = vec![0, 0, 0, 2, 6, 7, 0, 0, 0, 3, 0x65, 1, 2];
        assert!(to_start_codes(&mut frame));
        assert_eq!(frame, [0, 0, 0, 1, 6, 7, 0, 0, 0, 1, 0x65, 1, 2]);
        assert!(is_key_frame(&frame));
        assert!(!is_key_frame(&[0, 0, 0, 1, 0x41, 1]));
    }

    #[test]
    fn refuses_what_does_not_fit() {
        for end in 0..AVCC.len() {
            assert_eq!(parameters(&AVCC[..end]), None);
        }
        assert_eq!(parameters(&[1; MAX_PARAMETERS + 1]), None);
        // the lengths of the sets, and the kinds
        for (at, value) in [(6, 0xFF), (7, 200), (8, 0x68), (12, 0xFF), (13, 3), (14, 0x67)] {
            let mut avcc = AVCC.to_vec();
            avcc[at] = value;
            assert_eq!(parameters(&avcc), None, "byte {at}");
        }
        for frame in [&[0, 0, 0][..], &[0, 0, 0, 0], &[0, 0, 0, 5, 1, 2], &[0xFF; 9], &[0, 0, 0, 1, 1, 0]] {
            assert!(!to_start_codes(&mut frame.to_vec()), "{frame:?}");
        }
    }
}
