/// Returns the silence to insert and packet frames to skip on the QPC timeline.
pub fn align_packet(
    qpc: u64,
    start: u64,
    frequency: u64,
    sample_rate: u64,
    written: u64,
    samples: u32,
) -> (u64, u32) {
    let delta = (i128::from(qpc) - i128::from(start)) * i128::from(sample_rate);
    let frequency = i128::from(frequency);
    let expected = (delta + delta.signum() * (frequency / 2)) / frequency;
    let offset = expected - i128::from(written);
    // Allow a millisecond of timestamp jitter without inserting or dropping PCM.
    if offset.abs() <= i128::from(sample_rate.div_ceil(1_000)) {
        (0, 0)
    } else if offset > 0 {
        (offset as u64, 0)
    } else {
        (0, (-offset).min(i128::from(samples)) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::align_packet;

    const HZ: u64 = 10_000_000;
    const RATE: u64 = 48_000;
    const START: u64 = 30 * HZ;

    #[test]
    fn fills_a_gap_without_a_discontinuity_flag() {
        assert_eq!(align_packet(START, START, HZ, RATE, 0, 480), (0, 0));
        assert_eq!(
            align_packet(START + HZ, START, HZ, RATE, 480, 480),
            (47_520, 0)
        );
    }

    #[test]
    fn trims_overlaps_and_discards_fully_covered_packets() {
        let packet = START + HZ / 100;
        assert_eq!(align_packet(packet, START, HZ, RATE, 720, 480), (0, 240));
        assert_eq!(align_packet(packet, START, HZ, RATE, 960, 480), (0, 480));
    }

    #[test]
    fn ignores_sub_millisecond_jitter() {
        let packet = START + HZ / 100;
        assert_eq!(
            align_packet(packet + HZ / 2_000, START, HZ, RATE, 480, 480),
            (0, 0)
        );
        assert_eq!(
            align_packet(packet - HZ / 2_000, START, HZ, RATE, 480, 480),
            (0, 0)
        );
    }
}
